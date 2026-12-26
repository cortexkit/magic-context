//! Map Magic Context 0.49 history onto the imported chat without renumbering
//! the old context database or the installed runner transcript.

use std::{
    collections::{HashMap, HashSet},
    ops::RangeInclusive,
    path::Path,
};

use cortexkit_role_compaction::read::Cursor;
use rusqlite::{params, Connection};

use super::harness_map::stored_harnesses;
use super::list::ImportList;
use super::opencode1;
use super::wire::{
    Cause, ListMismatchCause, NotFoundDetail, Refusal, Source, StoreUnavailableCause,
};
use crate::move_renumber::{HostMessage, Numbering, PiSummaryRange, PluginSlot};

/// A retained compartment in destination runner coordinates.
#[derive(Debug)]
pub struct SummaryPosition {
    pub id: i64,
    pub harness: &'static str,
    pub sequence: i64,
    pub start_message: i64,
    pub end_message: i64,
    pub start_message_id: String,
    pub end_message_id: String,
    /// First through last covered row indices, which may enclose unnumbered
    /// markers. Absent for history before an OMP reset.
    pub covered_rows: Option<RangeInclusive<usize>>,
}

/// The legacy numbering validates the source and finds row spans; only
/// native entries and ids are written to the destination.
#[derive(Debug)]
pub struct Positions<'a> {
    pub rows: &'a [HostMessage],
    pub summaries: Vec<SummaryPosition>,
    pub summaries_left_out: u64,
    pub alignment_warnings: u64,
    pub omp_offset: Option<i64>,
    rows_by_id: HashMap<String, usize>,
    rows_by_entry: HashMap<u64, usize>,
    logical_ordinals: Vec<Option<i64>>,
    mappings: HashMap<&'static str, Mapping>,
    /// Magic Context 0.49's own ordinal for each message, read once for the
    /// session's harnesses before the first OpenCode harness is mapped.
    history: Option<History>,
}

#[derive(Debug)]
enum Mapping {
    Native,
    Plugin(Numbering),
    Omp(Numbering, i64),
    /// Stored ordinals translate through the message 0.49 recorded at each
    /// ordinal (`message_history_source`) to that message's list entry.
    History,
    /// The list numbers rows 0.49 didn't, and no usable record says which
    /// message a stored ordinal names. Summaries sit where their own ids are;
    /// a bare ordinal has no place.
    Ids,
}

/// The `message_history_source` rows of a session: the ordinal 0.49 gave each
/// message it numbered. This is the ground truth for what a stored ordinal
/// names, whatever numbering the runner's list uses.
#[derive(Debug, Default)]
struct History {
    /// Ascending by ordinal: the ordinal, the message id, and the message's
    /// row in the runner's list when the list carries it.
    ordinals: Vec<(i64, String, Option<usize>)>,
    /// One ordinal per message and one message per ordinal, with the list
    /// entries of the recorded messages rising in ordinal order. Only then
    /// can an ordinal be translated through the message it names.
    usable: bool,
    /// Every listed message 0.49 numbered has its own ordinal as its list
    /// entry, so the list's numbering already is 0.49's.
    matches_list: bool,
}

impl History {
    fn read(
        snapshot: &Connection,
        session: &str,
        family: &[&str],
        out: &Positions<'_>,
    ) -> Result<Self, Refusal> {
        let exists: bool = snapshot
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master
                 WHERE type = 'table' AND name = 'message_history_source')",
                [],
                |row| row.get(0),
            )
            .map_err(snapshot_error)?;
        let mut rows = Vec::new();
        if exists {
            let mut statement = snapshot
                .prepare(
                    "SELECT message_ordinal, message_id FROM message_history_source
                     WHERE session_id = ?1 AND harness = ?2",
                )
                .map_err(snapshot_error)?;
            for harness in family {
                let found = statement
                    .query_map(params![session, harness], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(snapshot_error)?;
                for row in found {
                    rows.push(row.map_err(snapshot_error)?);
                }
            }
        }
        // The same message recorded under two harnesses at one ordinal is
        // one fact, not a conflict.
        rows.sort();
        rows.dedup();
        let mut ids = HashSet::new();
        let mut usable = !rows.is_empty();
        let mut matches_list = true;
        let mut previous: Option<(i64, u64)> = None;
        let ordinals = rows
            .into_iter()
            .map(|(ordinal, mid)| {
                usable &= previous.is_none_or(|(before, _)| before < ordinal);
                usable &= ids.insert(mid.clone());
                let row = out.row_for(&mid);
                if let Some(entry) = row.and_then(|row| out.rows[row].entry) {
                    usable &= previous.is_none_or(|(_, before)| before < entry);
                    matches_list &= entry as i64 == ordinal;
                    previous = Some((ordinal, entry));
                } else {
                    previous = Some((ordinal, previous.map_or(0, |(_, entry)| entry)));
                }
                (ordinal, mid, row)
            })
            .collect();
        Ok(Self {
            ordinals,
            usable,
            matches_list,
        })
    }

    /// Translating through the recorded messages is needed: the list numbers
    /// some row 0.49 didn't (an OpenCode 2 `model-switched` row), so identity
    /// would move later ordinals onto the wrong rows.
    fn translates(&self) -> bool {
        self.usable && !self.matches_list
    }

    /// The message 0.49 recorded at `ordinal`, and its list row if listed.
    fn at(&self, ordinal: i64) -> Option<(&str, Option<usize>)> {
        let index = self
            .ordinals
            .binary_search_by_key(&ordinal, |(stored, _, _)| *stored)
            .ok()?;
        let (_, mid, row) = &self.ordinals[index];
        Some((mid.as_str(), *row))
    }

    /// The first and last list entries of the messages recorded at `start`
    /// through `end`. A message the list leaves out or carries without an
    /// entry is skipped, so a boundary on one moves inward. An ordinal 0.49
    /// never gave a message maps to nothing rather than to whichever row the
    /// list numbers there.
    fn range(&self, rows: &[HostMessage], start: i64, end: i64) -> Option<(i64, i64)> {
        let from = self
            .ordinals
            .partition_point(|(stored, _, _)| *stored < start);
        let through = self
            .ordinals
            .partition_point(|(stored, _, _)| *stored <= end);
        let mut entries = self.ordinals[from..through]
            .iter()
            .filter_map(|(_, _, row)| row.and_then(|row| rows[row].entry));
        let first = entries.next()?;
        let last = entries.next_back().unwrap_or(first);
        Some((first as i64, last as i64))
    }
}

impl Positions<'_> {
    /// Find a listed row by its source id, even if the plugin never numbered
    /// it. A `synth-user-<id>` names the first tool result in a run the Pi
    /// plugin grouped into a synthetic user message.
    pub fn row_for(&self, source_mid: &str) -> Option<usize> {
        self.rows_by_id.get(source_mid).copied()
    }

    /// The source position during OMP alignment, not an address for a write.
    pub fn ordinal_at_row(&self, index: usize) -> Option<i64> {
        self.logical_ordinals.get(index).copied().flatten()
    }

    /// Translate a source range into the same coordinates as the copied summaries.
    pub fn range(&self, harness: &str, start: i64, end: i64) -> Option<(i64, i64)> {
        if start < 1 || start > end {
            return None;
        }
        match self.mappings.get(harness)? {
            Mapping::Native => {
                self.native_rows(start, end)?;
                Some((start, end))
            }
            Mapping::Plugin(numbering) => numbering.range(start, end),
            Mapping::Omp(numbering, offset) => {
                numbering.range((start - offset).max(1), end - offset)
            }
            Mapping::History => self.history.as_ref()?.range(self.rows, start, end),
            Mapping::Ids => None,
        }
    }

    /// Translate one stored ordinal. An OpenCode 2 chat without mapped
    /// history keeps an ordinal the list numbers as it is; a mapped harness
    /// answers only through its mapping, so a translated ordinal never falls
    /// back to the raw number.
    pub fn ordinal(&self, harness: &str, old: i64) -> Option<i64> {
        self.range(harness, old, old)
            .map(|range| range.0)
            .or_else(|| {
                (harness == "opencode2"
                    && old > 0
                    && !self.mappings.contains_key(harness)
                    && self.rows.iter().any(|row| row.entry == Some(old as u64)))
                .then_some(old)
            })
    }

    /// Detached summaries have no native entry to cut through.
    pub fn cut(&self) -> Option<(u64, &str)> {
        let end = self
            .summaries
            .iter()
            .rev()
            .find_map(|summary| summary.covered_rows.as_ref().map(|range| *range.end()))?;
        Some((self.rows[end].entry?, &self.rows[end].mid))
    }

    fn native_rows(&self, first: i64, last: i64) -> Option<RangeInclusive<usize>> {
        let start = *self.rows_by_entry.get(&(first as u64))?;
        let end = *self.rows_by_entry.get(&(last as u64))?;
        Some(start..=end)
    }

    fn bind_id(&mut self, mid: &str, index: usize) -> Result<(), Refusal> {
        if mid.is_empty()
            || self
                .rows_by_id
                .get(mid)
                .is_some_and(|&other| other != index)
        {
            return Err(mismatch(
                ListMismatchCause::InvalidMessages,
                "Message ids must identify a single list row.",
            ));
        }
        if !self.rows_by_id.contains_key(mid) {
            self.rows_by_id.insert(mid.to_owned(), index);
        }
        Ok(())
    }
}

impl<'a> Positions<'a> {
    fn empty(rows: &'a [HostMessage]) -> Self {
        Self {
            rows,
            summaries: Vec::new(),
            summaries_left_out: 0,
            alignment_warnings: 0,
            omp_offset: None,
            rows_by_id: HashMap::new(),
            rows_by_entry: HashMap::new(),
            logical_ordinals: Vec::new(),
            mappings: HashMap::new(),
            history: None,
        }
    }

    fn history(&self) -> &History {
        static EMPTY: History = History {
            ordinals: Vec::new(),
            usable: false,
            matches_list: true,
        };
        self.history.as_ref().unwrap_or(&EMPTY)
    }
}

#[derive(Clone, Debug)]
struct StoredSummary {
    id: i64,
    // sequence, first and last plugin ordinal, first and last plugin id
    range: PiSummaryRange,
}

/// Build positions from a private import snapshot. `opencode_db` must come
/// from the listing source, not from an import request or a default path.
/// Summaries past the last listed message are only counted. Their rows stay
/// in the snapshot: other imports read the same file, and a longer list of
/// this chat can still use them.
pub fn build<'a>(
    snapshot: &Connection,
    source: &Source,
    list: &'a ImportList,
    opencode_db: Option<&Path>,
) -> Result<Positions<'a>, Refusal> {
    plan(Some(snapshot), source, list, opencode_db)
}

pub(super) fn plan<'a>(
    snapshot: Option<&Connection>,
    source: &Source,
    list: &'a ImportList,
    opencode_db: Option<&Path>,
) -> Result<Positions<'a>, Refusal> {
    let harnesses = stored_harnesses(&source.harness).ok_or_else(|| Refusal::NotFound {
        message: "The source harness is not supported for import.".into(),
        detail: NotFoundDetail {
            harness: source.harness.clone(),
        },
    })?;
    let mut positions = Positions::empty(&list.messages);
    let Some(snapshot) = snapshot else {
        validate_unmapped(list)?;
        return Ok(positions);
    };
    for &harness in harnesses {
        let summaries = load_summaries(snapshot, &source.session, harness)?;
        if list.messages.is_empty() {
            positions.summaries_left_out += summaries.len() as u64;
            continue;
        }
        // An OpenCode 2 chat with no summaries or tags can still hold bare
        // ordinals (a session note's anchor, the search indexer's progress).
        // Where 0.49's recorded numbering differs from the list's, the raw
        // ordinal names another row, so its recorded history is mapped too.
        if summaries.is_empty()
            && !has_tags(snapshot, &source.session, harness)?
            && !(harness == "opencode2"
                && list.newest.is_some()
                && has_history(snapshot, &source.session, harness)?)
        {
            continue;
        }
        let newest = validate_list(list, &mut positions)?;
        map_history(
            snapshot,
            &mut positions,
            (harness, harnesses),
            &source.session,
            summaries,
            &newest,
            opencode_db,
        )?;
    }
    if positions.rows_by_id.is_empty() {
        validate_unmapped(list)?;
    }
    // The copy writes detached summaries before every mapped one. Each
    // harness keeps them in its own prefix, but nothing orders one harness's
    // history against another's, so they can't be mixed.
    for detached in positions
        .summaries
        .iter()
        .filter(|s| s.covered_rows.is_none())
    {
        if positions
            .summaries
            .iter()
            .any(|s| s.covered_rows.is_some() && s.harness != detached.harness)
        {
            return Err(gap(detached.sequence));
        }
    }
    positions
        .summaries
        .sort_by_key(|summary| summary.start_message);
    for pair in positions.summaries.windows(2) {
        if pair[0].covered_rows.is_some() && pair[0].end_message >= pair[1].start_message {
            let cause = if pair[0].harness != pair[1].harness {
                ListMismatchCause::MixedHistoryOverlap
            } else {
                ListMismatchCause::OrdinalUnanchored
            };
            return Err(mismatch(cause, "Retained summary ranges overlap."));
        }
    }
    Ok(positions)
}

fn validate_unmapped(list: &ImportList) -> Result<(), Refusal> {
    if list.newest.is_some() || list.messages.iter().any(|row| row.entry.is_some()) {
        // A chat without compartments or tags still needs a valid runner
        // list, but unproven legacy search rows must not gain a mapping.
        validate_list(list, &mut Positions::empty(&list.messages))?;
    }
    Ok(())
}

fn validate_list(list: &ImportList, out: &mut Positions<'_>) -> Result<Cursor, Refusal> {
    let newest = list.newest.as_ref().ok_or_else(|| {
        mismatch(
            ListMismatchCause::NotAtNewest,
            "The list has no newest cursor.",
        )
    })?;
    if out.rows_by_id.is_empty() {
        let mut previous = 0;
        for (index, row) in list.messages.iter().enumerate() {
            let source_id = row.source_mid.as_deref().unwrap_or(&row.mid);
            out.bind_id(&row.mid, index)?;
            out.bind_id(source_id, index)?;
            match row.entry {
                Some(entry) if entry <= previous || entry > i64::MAX as u64 => {
                    return Err(mismatch(
                        ListMismatchCause::InvalidMessages,
                        "Native list entries must be positive and rise in host order.",
                    ));
                }
                Some(entry) => {
                    previous = entry;
                    out.rows_by_entry.insert(entry, index);
                    out.logical_ordinals.push(Some(entry as i64));
                }
                None => out.logical_ordinals.push(None),
            }
        }
        if !out.rows_by_entry.get(&previous).is_some_and(|&index| {
            previous == newest.ordinal && list.messages[index].mid == newest.mid
        }) {
            return Err(mismatch(
                ListMismatchCause::NotAtNewest,
                "The list ends before its newest cursor.",
            ));
        }
    }
    Ok(Cursor::new(
        newest.ordinal,
        newest.mid.clone(),
        newest.digest.clone().unwrap_or_default(),
    ))
}

fn load_summaries(
    snapshot: &Connection,
    session: &str,
    harness: &str,
) -> Result<Vec<StoredSummary>, Refusal> {
    let mut statement = snapshot
        .prepare(
            "SELECT id, sequence, start_message, end_message, start_message_id, end_message_id
         FROM compartments WHERE session_id = ?1 AND harness = ?2 ORDER BY sequence",
        )
        .map_err(snapshot_error)?;
    let rows = statement
        .query_map(params![session, harness], |row| {
            Ok(StoredSummary {
                id: row.get(0)?,
                range: (
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                    row.get::<_, Option<String>>(5)?.unwrap_or_default(),
                ),
            })
        })
        .map_err(snapshot_error)?;
    rows.collect::<rusqlite::Result<_>>()
        .map_err(snapshot_error)
}

fn has_tags(snapshot: &Connection, session: &str, harness: &str) -> Result<bool, Refusal> {
    snapshot
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM tags WHERE session_id = ?1 AND harness = ?2)",
            params![session, harness],
            |row| row.get(0),
        )
        .map_err(snapshot_error)
}

fn has_history(snapshot: &Connection, session: &str, harness: &str) -> Result<bool, Refusal> {
    snapshot
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master
             WHERE type = 'table' AND name = 'message_history_source')",
            [],
            |row| row.get::<_, bool>(0),
        )
        .and_then(|exists| {
            if !exists {
                return Ok(false);
            }
            snapshot.query_row(
                "SELECT EXISTS(SELECT 1 FROM message_history_source
                 WHERE session_id = ?1 AND harness = ?2)",
                params![session, harness],
                |row| row.get(0),
            )
        })
        .map_err(snapshot_error)
}

fn pi_numbering(out: &mut Positions<'_>, newest: &Cursor) -> Result<Numbering, Refusal> {
    let rows: Vec<_> = out
        .rows
        .iter()
        .map(|row| HostMessage {
            mid: row.source_mid.as_ref().unwrap_or(&row.mid).clone(),
            source_mid: None,
            entry: row.entry,
            source_entry: row.source_entry,
            merged_into: row.merged_into,
            added: row.added,
            finished_summary: row.finished_summary,
            pi: row.pi.clone(),
            parts: Vec::new(),
            numbers: Vec::new(),
            source_parts: None,
        })
        .collect();
    let latest = out.rows_by_entry[&newest.ordinal];
    let cursor = Cursor::new(
        newest.ordinal,
        rows[latest].mid.clone(),
        newest.digest.clone(),
    );
    let numbering = Numbering::pi(&rows, &cursor).map_err(numbering_error)?;
    for slot in numbering.plugin_slots() {
        if let Some(first) = slot.mid.strip_prefix("synth-user-") {
            if let Some(row) = out.row_for(first) {
                out.bind_id(slot.mid, row)?;
            }
        }
    }
    Ok(numbering)
}

fn provenance(
    snapshot: &Connection,
    session: &str,
    harness: &str,
) -> Result<Vec<(i64, String)>, Refusal> {
    let mut statement = snapshot
        .prepare(
            "SELECT message_ordinal, message_id FROM message_history_source
         WHERE session_id = ?1 AND harness = ?2 ORDER BY message_ordinal",
        )
        .map_err(snapshot_error)?;
    let rows = statement
        .query_map(params![session, harness], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .map_err(snapshot_error)?;
    rows.collect::<rusqlite::Result<_>>()
        .map_err(snapshot_error)
}

fn map_history(
    snapshot: &Connection,
    out: &mut Positions<'_>,
    (harness, family): (&'static str, &[&str]),
    session: &str,
    mut summaries: Vec<StoredSummary>,
    newest: &Cursor,
    opencode_db: Option<&Path>,
) -> Result<(), Refusal> {
    let pi = match harness {
        "pi" | "omp" => Some(pi_numbering(out, newest)?),
        _ => None,
    };
    if pi.is_none() && out.history.is_none() {
        out.history = Some(History::read(snapshot, session, family, out)?);
    }
    let last_listed = summaries
        .iter()
        .rposition(|summary| out.row_for(&summary.range.4).is_some());
    let provenance = if pi.is_some() {
        provenance(snapshot, session, harness)?
    } else {
        Vec::new()
    };
    let offset = if harness == "omp" {
        let numbering = pi.as_ref().expect("OMP uses Pi numbering");
        out.logical_ordinals.fill(None);
        bind_omp_rows(out, numbering, 0);
        Some(omp_offset(out, &summaries, last_listed, &provenance)?)
    } else {
        None
    };
    let last_historical = offset.and_then(|offset| {
        summaries.iter().rposition(|summary| {
            summary.range.2 <= offset
                && out.row_for(&summary.range.3).is_none()
                && out.row_for(&summary.range.4).is_none()
        })
    });
    let keep = last_listed
        .max(last_historical)
        .map_or(0, |index| index + 1);
    out.summaries_left_out += (summaries.len() - keep) as u64;
    summaries.truncate(keep);

    // Rows the OpenCode 2 conversion added to a converted OpenCode 1 chat.
    let mut added = HashSet::new();
    let mapping = match (pi, offset) {
        (Some(numbering), Some(offset)) => {
            let numbering = align_omp(numbering, &summaries, &provenance, offset, session)?;
            let last = (numbering.plugin_slots().len() as i64).checked_add(offset);
            if last.is_none() {
                return Err(mismatch(
                    ListMismatchCause::OmpOffsetConflict,
                    "OMP ordinals exceed the stored integer range.",
                ));
            }
            out.logical_ordinals.fill(None);
            bind_omp_rows(out, &numbering, offset);
            out.omp_offset = Some(offset);
            Mapping::Omp(numbering, offset)
        }
        (Some(numbering), None) => Mapping::Plugin(
            numbering
                .align_pi_summaries(snapshot, harness, session, || {
                    Ok(summaries
                        .iter()
                        .map(|summary| summary.range.clone())
                        .collect())
                })
                .map_err(numbering_error)?,
        ),
        (None, _) if harness == "opencode" => {
            let converted = opencode1::converted_order(opencode_db, session, out.rows)?;
            added = converted
                .iter()
                .filter(|row| row.added)
                .map(|row| row.mid.clone())
                .collect();
            Mapping::Plugin(Numbering::opencode(&converted, newest).map_err(numbering_error)?)
        }
        (None, _) => Mapping::Native,
    };
    if let Mapping::Plugin(numbering) | Mapping::Omp(numbering, _) = &mapping {
        for warning in numbering.alignment_warnings() {
            if fallback_in_prefix(warning, &summaries) {
                return Err(mismatch(ListMismatchCause::PiAlignmentFallback, warning));
            }
            out.alignment_warnings += 1;
        }
    }
    let converted_plugin = harness == "opencode" && matches!(mapping, Mapping::Plugin(_));
    let retry = converted_plugin.then(|| summaries.clone());
    let mut by_ids = false;
    let (mapping, mapped) = match translate_summaries(
        out,
        harness,
        &mapping,
        summaries,
        &provenance,
        &added,
        &mut by_ids,
    ) {
        Ok(mapped) if by_ids && !out.history().usable => (Mapping::Ids, mapped),
        // Summaries that fit the list's own numbering keep it, but an
        // OpenCode 2 chat whose list numbers rows 0.49 didn't translates
        // its other ordinals through the messages 0.49 recorded.
        Ok(mapped) if matches!(mapping, Mapping::Native) && out.history().translates() => {
            (Mapping::History, mapped)
        }
        Ok(mapped) => (mapping, mapped),
        // A converted OpenCode 1 chat whose summaries don't fit the
        // plugin's numbering may already be in the list's numbering. Its
        // recorded history decides, and without that its message ids. When
        // they prove nothing either, the plugin's refusal stands.
        Err(plugin) => {
            let Some(summaries) = retry else {
                return Err(plugin);
            };
            let mut translate = |mapping: &Mapping| {
                translate_summaries(
                    out,
                    harness,
                    mapping,
                    summaries.clone(),
                    &provenance,
                    &added,
                    &mut by_ids,
                )
            };
            match translate(&Mapping::History) {
                Ok(mapped) => {
                    tracing::info!(
                        plugin_refusal = %refusal_text(&plugin),
                        summaries = mapped.len(),
                        "ck-mc: import: OpenCode 1 summaries map through the message history 0.49 recorded, not the plugin numbering"
                    );
                    (Mapping::History, mapped)
                }
                // The stored numbers of an old chat can have a gap where a
                // message was removed later. The ids still say where each
                // summary lies.
                Err(history) => match translate(&Mapping::Ids) {
                    Ok(mapped) => {
                        if out.history().usable {
                            (Mapping::History, mapped)
                        } else {
                            (Mapping::Ids, mapped)
                        }
                    }
                    Err(_) => {
                        tracing::warn!(
                            plugin_refusal = %refusal_text(&plugin),
                            history_refusal = %refusal_text(&history),
                            history_usable = out.history().usable,
                            "ck-mc: import: OpenCode 1 summaries fit neither the plugin numbering nor the recorded message history"
                        );
                        return Err(plugin);
                    }
                },
            }
        }
    };
    out.summaries.extend(mapped);
    out.mappings.insert(harness, mapping);
    Ok(())
}

fn refusal_text(refusal: &Refusal) -> String {
    match refusal {
        Refusal::ListMismatch { message, detail } => format!("{:?}: {message}", detail.cause),
        other => format!("{other:?}"),
    }
}

fn fallback_in_prefix(warning: &str, summaries: &[StoredSummary]) -> bool {
    if !warning.starts_with("pi_alignment_fallback:") || summaries.is_empty() {
        return false;
    }
    // A prior move record can contain warnings about a summary that is absent
    // from the retained prefix. A warning without a recognizable sequence
    // cannot establish that the retained summaries are safe.
    let sequence = warning
        .strip_prefix("pi_alignment_fallback: summary ")
        .and_then(|description| description.split_once(' '))
        .and_then(|(sequence, _)| sequence.parse::<i64>().ok());
    sequence.is_none_or(|sequence| summaries.iter().any(|summary| summary.range.0 == sequence))
}

fn omp_offset(
    out: &Positions<'_>,
    summaries: &[StoredSummary],
    last_listed: Option<usize>,
    provenance: &[(i64, String)],
) -> Result<i64, Refusal> {
    let mut offset = None;
    let mut observe = |stored: i64, mid: &str| {
        let Some(relative) = out.row_for(mid).and_then(|row| out.ordinal_at_row(row)) else {
            return Ok(());
        };
        let candidate = stored.checked_sub(relative).filter(|&value| value >= 0);
        if candidate.is_none() || offset.is_some_and(|offset| candidate != Some(offset)) {
            return Err(mismatch(
                ListMismatchCause::OmpOffsetConflict,
                format!("OMP offset evidence disagrees at {mid}."),
            ));
        }
        offset = candidate;
        Ok(())
    };
    if let Some(last) = last_listed {
        for summary in &summaries[..=last] {
            let (_, start, end, start_id, end_id) = &summary.range;
            observe(*start, start_id)?;
            observe(*end, end_id)?;
        }
    }
    for (ordinal, mid) in provenance {
        observe(*ordinal, mid)?;
    }
    Ok(offset.unwrap_or_else(|| {
        // With no visible anchor, unlisted history precedes the reset. A
        // summary that starts on the list but ends off it is not such history.
        summaries
            .iter()
            .take_while(|summary| out.row_for(&summary.range.3).is_none())
            .map(|summary| summary.range.2)
            .max()
            .unwrap_or(0)
            .max(0)
    }))
}

fn align_omp(
    numbering: Numbering,
    summaries: &[StoredSummary],
    provenance: &[(i64, String)],
    offset: i64,
    session: &str,
) -> Result<Numbering, Refusal> {
    let first = numbering.plugin_slots().next().map_or("", |slot| slot.mid);
    let ranges: Vec<_> = summaries
        .iter()
        .filter(|summary| summary.range.2 > offset)
        .map(|summary| {
            let (sequence, start, end, start_id, end_id) = &summary.range;
            // A summary may start before the reset. Align only its surviving
            // intersection with the list; its stored start remains unchanged.
            let start_id = if *start <= offset {
                first.to_owned()
            } else {
                start_id.clone()
            };
            (
                *sequence,
                start.saturating_sub(offset).max(1),
                end - offset,
                start_id,
                end_id.clone(),
            )
        })
        .collect();
    numbering
        .align_pi_ranges(&ranges, session, |after, before| {
            let first = provenance.partition_point(|(ordinal, _)| *ordinal <= after + offset);
            let end = provenance.partition_point(|(ordinal, _)| *ordinal < before + offset);
            Ok(provenance[first..end]
                .iter()
                .map(|(ordinal, mid)| (ordinal - offset, mid.clone()))
                .collect())
        })
        .map_err(numbering_error)
}

fn bind_omp_rows(out: &mut Positions<'_>, numbering: &Numbering, offset: i64) {
    let mut exact = vec![false; out.rows.len()];
    for (index, slot) in numbering.plugin_slots().enumerate() {
        if let Some(&row) = slot
            .entry
            .as_ref()
            .and_then(|entry| out.rows_by_entry.get(entry))
        {
            out.logical_ordinals[row] = Some(offset + index as i64 + 1);
            exact[row] = true;
        }
    }
    for (index, slot) in numbering.plugin_slots().enumerate() {
        let (Some(first), Some(last)) = (slot.first, slot.through) else {
            continue;
        };
        let start = out.rows_by_entry[&first];
        let end = out.rows_by_entry[&last];
        for ((row, exact), ordinal) in out.rows[start..=end]
            .iter()
            .zip(&exact[start..=end])
            .zip(&mut out.logical_ordinals[start..=end])
        {
            if *exact || row.entry.is_none() {
                continue;
            }
            let folded_result = row.pi.as_ref().is_some_and(|pi| {
                pi.kind == "message"
                    && pi.role.as_deref() == Some("toolResult")
                    && pi.has_tool_call_id
            });
            // Give skipped rows the preceding plugin message's ordinal. Tool
            // results with a call id instead belong to the plugin message that
            // includes their content: the next user message or a synthetic one.
            if folded_result || ordinal.is_none() {
                *ordinal = Some(offset + index as i64 + 1);
            }
        }
    }
}

fn translate_summaries(
    out: &Positions<'_>,
    harness: &'static str,
    mapping: &Mapping,
    summaries: Vec<StoredSummary>,
    provenance: &[(i64, String)],
    added: &HashSet<String>,
    by_ids: &mut bool,
) -> Result<Vec<SummaryPosition>, Refusal> {
    let (slots, offset): (Vec<_>, _) = match mapping {
        Mapping::Native | Mapping::History | Mapping::Ids => (Vec::new(), 0),
        Mapping::Plugin(numbering) => (numbering.plugin_slots().collect(), 0),
        Mapping::Omp(numbering, offset) => (numbering.plugin_slots().collect(), *offset),
    };
    let first_listed = slots.iter().position(|slot| slot.first.is_some());
    // Native list entries rise in host order (`validate_list`), so this is
    // sorted and a summary's listed rows can be found by binary search.
    let native_entries: Vec<i64> = match mapping {
        Mapping::Native => out
            .rows
            .iter()
            .filter_map(|row| row.entry)
            .map(|e| e as i64)
            .collect(),
        _ => Vec::new(),
    };
    let mut previous_end = 0;
    let mut mapped_before = false;
    summaries
        .into_iter()
        .map(|summary| {
            let (sequence, start, end, start_id, end_id) = summary.range;
            let unmapped = || {
                mismatch(
                    ListMismatchCause::OrdinalUnmapped,
                    format!("Summary {sequence} has no mapped range."),
                )
            };
            if start <= previous_end || end < start {
                return Err(mismatch(
                    ListMismatchCause::OrdinalUnanchored,
                    format!("Summary {sequence} does not follow the preceding range."),
                ));
            }
            previous_end = end;
            let mut mapped = SummaryPosition {
                id: summary.id,
                harness,
                sequence,
                start_message: start,
                end_message: end,
                start_message_id: start_id,
                end_message_id: end_id,
                covered_rows: None,
            };
            if matches!(mapping, Mapping::Omp(_, _)) && end <= offset {
                if out.row_for(&mapped.start_message_id).is_some()
                    || out.row_for(&mapped.end_message_id).is_some()
                {
                    return Err(mismatch(
                        ListMismatchCause::OmpOffsetConflict,
                        format!(
                            "Summary {sequence} lies before the OMP reset but names a listed row."
                        ),
                    ));
                }
                detach(&mut mapped);
                return Ok(mapped);
            }

            let entries = match mapping {
                // Third-Party Harnesses lists prompts that OpenCode's own
                // conversion had lost. 0.49 never counted them, so each one
                // moves every later summary written in OpenCode 2 by one.
                Mapping::Native => match native_span(out, &native_entries, &mapped) {
                    Some(listed) => listed,
                    None => {
                        let recorded = history_span(out, added, &mapped);
                        *by_ids |= recorded.is_none();
                        match recorded.or_else(|| id_span(out, &mapped).map(Some)) {
                            Some(listed) => listed,
                            None => {
                                let listed = listed_span(&native_entries, start, end);
                                log_unanchored(out, &mapped, listed);
                                return Err(unanchored(sequence));
                            }
                        }
                    }
                },
                Mapping::History => match history_span(out, added, &mapped) {
                    Some(listed) => listed,
                    None => {
                        let listed = out.history().range(out.rows, start, end);
                        log_unanchored(out, &mapped, listed);
                        return Err(unanchored(sequence));
                    }
                },
                Mapping::Ids => match id_span(out, &mapped) {
                    Some(listed) => Some(listed),
                    None => {
                        log_unanchored(out, &mapped, None);
                        return Err(unanchored(sequence));
                    }
                },
                Mapping::Plugin(_) | Mapping::Omp(_, _) => {
                    let first = ((start - offset).max(1) - 1) as usize;
                    let end_exclusive = (end - offset) as usize;
                    let covered = slots
                        .get(first..end_exclusive)
                        .filter(|slots| !slots.is_empty())
                        .ok_or_else(unmapped)?;
                    let mut only_unlisted = true;
                    for (relative, slot) in (first..).zip(covered) {
                        if slot.first.is_some() {
                            continue;
                        }
                        // The runner's list carries only what the model is sent,
                        // so a source message with nothing to send (an empty user
                        // message) has no row. Its plugin number still exists;
                        // the listed rows around it keep their own positions.
                        if unlisted(out, slot) {
                            continue;
                        }
                        only_unlisted = false;
                        let ordinal = offset + relative as i64 + 1;
                        let exact = matches!(harness, "pi" | "omp")
                            && slot.mid.is_empty()
                            && has_exact_provenance(out, provenance, ordinal);
                        let before_list = matches!(harness, "pi" | "omp")
                            && slot.mid.is_empty()
                            && first_listed.is_some_and(|first| relative < first);
                        if !exact && !before_list {
                            return Err(gap(sequence));
                        }
                    }
                    // A boundary on an unlisted message matches by its own id
                    // (`matches_boundary`); the range below then starts or ends
                    // at the nearest listed row inside the summary.
                    let first = covered.iter().filter_map(|slot| slot.first).min();
                    let last = covered.iter().filter_map(|slot| slot.through).max();
                    if (start > offset
                        && !matches_boundary(out, &covered[0], &mapped.start_message_id))
                        || !matches_boundary(
                            out,
                            &covered[covered.len() - 1],
                            &mapped.end_message_id,
                        )
                    {
                        let listed = first.zip(last).map(|(a, b)| (a as i64, b as i64));
                        log_unanchored(out, &mapped, listed);
                        return Err(unanchored(sequence));
                    }
                    match first.zip(last) {
                        Some((first, last)) => Some((first as i64, last as i64)),
                        // A summary of Pi rows the branch lost keeps its refusal.
                        None if !only_unlisted => return Err(unmapped()),
                        None => None,
                    }
                }
            };
            let Some(entries) = entries else {
                // Every message the summary covers is one the list leaves
                // out. Keep its text as a detached summary. The copy orders
                // detached summaries before every mapped one, so this is only
                // faithful while no mapped summary came before it.
                if mapped_before {
                    return Err(gap(sequence));
                }
                detach(&mut mapped);
                return Ok(mapped);
            };
            let rows = out.native_rows(entries.0, entries.1).ok_or_else(unmapped)?;
            (mapped.start_message, mapped.end_message) = entries;
            mapped
                .start_message_id
                .clone_from(&out.rows[*rows.start()].mid);
            mapped.end_message_id.clone_from(&out.rows[*rows.end()].mid);
            mapped.covered_rows = Some(rows);
            mapped_before = true;
            Ok(mapped)
        })
        .collect()
}

/// This summary has text but no native messages (see
/// move_renumber::detached_summary for the stored encoding).
fn detach(mapped: &mut SummaryPosition) {
    mapped.start_message = 0;
    mapped.end_message = 0;
    mapped.start_message_id.clear();
    mapped.end_message_id.clear();
}

/// A plugin-numbered message the list has no row for at all. A listed row
/// without an entry (a marker) is not one: its position is known and wrong.
fn unlisted(out: &Positions<'_>, slot: &PluginSlot<'_>) -> bool {
    !slot.mid.is_empty() && out.row_for(slot.mid).is_none()
}

/// The first and last listed entries from `start` through `end`.
fn listed_span(entries: &[i64], start: i64, end: i64) -> Option<(i64, i64)> {
    let from = entries.partition_point(|&entry| entry < start);
    let through = entries.partition_point(|&entry| entry <= end);
    let listed = &entries[from..through];
    listed.first().copied().zip(listed.last().copied())
}

/// The listed entries a native summary covers: `Some(None)` when the list
/// carries none of its messages, `None` when the stored ordinals aren't the
/// list's. The runner's list leaves out messages with nothing to send (an
/// empty user message), so an ordinal can have no listed row while the rows
/// around it keep their stored ordinals. A boundary on such an ordinal moves
/// to the nearest listed row inside the range. A boundary id the list does
/// carry must sit at exactly the stored ordinal: anywhere else means the
/// numbering differs.
fn native_span(
    out: &Positions<'_>,
    entries: &[i64],
    summary: &SummaryPosition,
) -> Option<Option<(i64, i64)>> {
    let (start, end) = (summary.start_message, summary.end_message);
    let listed = listed_span(entries, start, end);
    let anchored = |ordinal: i64, nearest: Option<i64>, stored: &str| {
        if nearest == Some(ordinal) {
            out.row_for(stored) == Some(out.rows_by_entry[&(ordinal as u64)])
        } else {
            out.row_for(stored).is_none()
        }
    };
    (anchored(start, listed.map(|span| span.0), &summary.start_message_id)
        && anchored(end, listed.map(|span| span.1), &summary.end_message_id))
    .then_some(listed)
}

/// The listed entries a summary covers when its stored ordinals are read
/// through the messages 0.49 recorded at them, or `None` when that record
/// doesn't confirm both boundaries. Each stored boundary must name the
/// summary's own boundary message there, with one exception at the end: a
/// message whose text the OpenCode 2 conversion split into a row of its own
/// (a `synthetic` row right after it) owns that row, so 0.49 may store the
/// split row's ordinal as the end while the end id names the message.
fn history_span(
    out: &Positions<'_>,
    added: &HashSet<String>,
    summary: &SummaryPosition,
) -> Option<Option<(i64, i64)>> {
    let history = out.history();
    let (start, end) = (summary.start_message, summary.end_message);
    let names = |ordinal: i64, stored: &str| {
        history
            .at(ordinal)
            .is_some_and(|(mid, _)| same_message(out, mid, stored))
    };
    let owns_split_row = || {
        let Some(owner) = out.row_for(&summary.end_message_id) else {
            return false;
        };
        history.at(end).is_some_and(|(mid, row)| {
            row == Some(owner + 1) && added.contains(mid) && names(end - 1, &summary.end_message_id)
        })
    };
    (history.usable
        && names(start, &summary.start_message_id)
        && (names(end, &summary.end_message_id) || owns_split_row()))
    .then(|| history.range(out.rows, start, end))
}

/// The listed entries from a summary's first message through its last, found
/// by their ids alone. Both have to be listed, in this order. That the
/// summaries don't overlap is checked for all of them together.
fn id_span(out: &Positions<'_>, summary: &SummaryPosition) -> Option<(i64, i64)> {
    let entry = |mid: &str| out.rows[out.row_for(mid)?].entry.map(|entry| entry as i64);
    let span = (
        entry(&summary.start_message_id)?,
        entry(&summary.end_message_id)?,
    );
    (span.0 <= span.1).then_some(span)
}

/// Two ids name one message: the same id, or the same list row.
fn same_message(out: &Positions<'_>, recorded: &str, stored: &str) -> bool {
    recorded == stored
        || out
            .row_for(recorded)
            .is_some_and(|row| out.row_for(stored) == Some(row))
}

/// The facts that tell a numbering shift from a missing row: where each
/// boundary id sits in the list, which rows hold the stored ordinals, and
/// which messages 0.49 recorded at them.
fn log_unanchored(out: &Positions<'_>, summary: &SummaryPosition, listed: Option<(i64, i64)>) {
    let at = |stored: &str| {
        out.row_for(stored).map_or_else(
            || "no row".to_owned(),
            |row| {
                format!(
                    "row {row} entry {:?} merged_into {:?}",
                    out.rows[row].entry, out.rows[row].merged_into
                )
            },
        )
    };
    let holder = |ordinal: i64| {
        out.rows_by_entry
            .get(&(ordinal as u64))
            .map_or("none", |&row| out.rows[row].mid.as_str())
    };
    let recorded = |ordinal: i64| out.history().at(ordinal).map_or("none", |(mid, _)| mid);
    tracing::warn!(
        sequence = summary.sequence,
        start = summary.start_message,
        end = summary.end_message,
        start_id = %summary.start_message_id,
        start_listed = %at(&summary.start_message_id),
        end_id = %summary.end_message_id,
        end_listed = %at(&summary.end_message_id),
        entry_at_start = holder(summary.start_message),
        entry_after_start = holder(summary.start_message + 1),
        entry_at_end = holder(summary.end_message),
        recorded_at_start = recorded(summary.start_message),
        recorded_at_end = recorded(summary.end_message),
        listed_span = ?listed,
        "ck-mc: import: a summary's boundary ids do not sit at its stored ordinals in the runner's list"
    );
}

fn matches_boundary(out: &Positions<'_>, slot: &PluginSlot<'_>, stored: &str) -> bool {
    slot.mid == stored
        || match (out.row_for(slot.mid), out.row_for(stored)) {
            (Some(expected), Some(actual)) => expected == actual,
            (None, None) => slot.mid.is_empty(),
            _ => false,
        }
}

fn has_exact_provenance(out: &Positions<'_>, provenance: &[(i64, String)], ordinal: i64) -> bool {
    let first = provenance.partition_point(|(stored, _)| *stored < ordinal);
    provenance[first..]
        .iter()
        .take_while(|(stored, _)| *stored == ordinal)
        .any(|(_, mid)| !mid.is_empty() && out.row_for(mid).is_none())
}

fn gap(sequence: i64) -> Refusal {
    mismatch(
        ListMismatchCause::InteriorGap,
        format!("Summary {sequence} covers an ordinal with no listed row."),
    )
}

fn unanchored(sequence: i64) -> Refusal {
    mismatch(
        ListMismatchCause::OrdinalUnanchored,
        format!("Summary {sequence} boundary ids do not match its stored ordinals."),
    )
}

pub(super) fn mismatch(cause: ListMismatchCause, message: impl Into<String>) -> Refusal {
    Refusal::ListMismatch {
        message: message.into(),
        detail: Cause { cause },
    }
}

pub(super) fn numbering_error(error: String) -> Refusal {
    let cause = match error.split_once(':').map(|(code, _)| code) {
        Some("ordinal_unanchored") => ListMismatchCause::OrdinalUnanchored,
        Some("renumber_conflict") => ListMismatchCause::RenumberConflict,
        Some("not_at_newest") => ListMismatchCause::NotAtNewest,
        Some("invalid_messages")
            if error.starts_with("invalid_messages: the list must end at the newest message") =>
        {
            ListMismatchCause::NotAtNewest
        }
        Some("invalid_messages") => ListMismatchCause::InvalidMessages,
        Some("order_differs") => ListMismatchCause::OrderDiffers,
        Some("added_row_first") => ListMismatchCause::AddedRowFirst,
        Some("ordinal_unmapped") => ListMismatchCause::OrdinalUnmapped,
        _ => ListMismatchCause::OrdinalUnanchored,
    };
    mismatch(cause, error)
}

fn snapshot_error(error: rusqlite::Error) -> Refusal {
    Refusal::StoreUnavailable {
        message: format!("Could not read the import snapshot's positions: {error}"),
        detail: Cause {
            cause: StoreUnavailableCause::SnapshotFailed,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pi_list() -> ImportList {
        ImportList {
            messages: serde_json::from_value(json!([
                {"mid": "u", "entry": 1, "pi": {"type": "message", "role": "user"}},
                {"mid": "a", "entry": 2, "pi": {"type": "message", "role": "assistant"}}
            ]))
            .unwrap(),
            tag_floor: None,
            newest: Some(super::super::list::ListNewest {
                ordinal: 2,
                mid: "a".into(),
                digest: None,
            }),
        }
    }

    #[test]
    fn pi_move_and_import_alignment_produce_the_same_mapping() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE schema_migrations_meta (key TEXT, value TEXT);
            CREATE TABLE compartments (session_id TEXT, harness TEXT, sequence INTEGER,
              start_message INTEGER, end_message INTEGER, start_message_id TEXT, end_message_id TEXT);
            INSERT INTO compartments VALUES ('s', 'pi', 1, 1, 3, 'u', 'a');
            CREATE TABLE message_history_source (session_id TEXT, harness TEXT, message_ordinal INTEGER, message_id TEXT);
            INSERT INTO message_history_source VALUES ('s', 'pi', 2, 'missing');").unwrap();
        let list = pi_list();
        let cursor = Cursor::new(2, "a", "");
        let numbering = || Numbering::pi(&list.messages, &cursor).unwrap();
        let moved = numbering().align_pi(&db, "pi", "s").unwrap();
        let imported = numbering()
            .align_pi_ranges(
                &[(1, 1, 3, "u".into(), "a".into())],
                "s",
                |after, before| {
                    assert_eq!((after, before), (1, 3));
                    Ok(vec![(2, "missing".into())])
                },
            )
            .unwrap();
        let slots = |numbering: &Numbering| {
            numbering
                .plugin_slots()
                .map(|s| (s.mid.to_owned(), s.entry, s.first, s.through))
                .collect::<Vec<_>>()
        };
        assert_eq!(slots(&imported), slots(&moved));
        assert_eq!(slots(&moved)[1], (String::new(), None, None, None));
        assert_eq!(imported.alignment_warnings(), moved.alignment_warnings());
    }

    #[test]
    fn pi_import_counts_other_warnings_and_refuses_a_fallback_in_its_prefix() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE schema_migrations_meta (key TEXT, value TEXT);
            CREATE TABLE compartments (id INTEGER, session_id TEXT, harness TEXT, sequence INTEGER,
              start_message INTEGER, end_message INTEGER, start_message_id TEXT, end_message_id TEXT);
            INSERT INTO compartments VALUES (1, 's', 'pi', 1, 1, 2, 'u', 'a');
            CREATE TABLE message_history_source (session_id TEXT, harness TEXT, message_ordinal INTEGER, message_id TEXT);").unwrap();
        let list = pi_list();
        let source = Source {
            harness: "pi".into(),
            session: "s".into(),
        };
        let numbering = Numbering::pi(&list.messages, &Cursor::new(2, "a", "")).unwrap();
        let record = |warnings: &[&str]| {
            json!({
                "state": "done", "checksum": numbering.checksum(), "alignment_warnings": warnings,
            })
            .to_string()
        };
        db.execute(
            "INSERT INTO schema_migrations_meta VALUES (?1, ?2)",
            params![
                crate::move_renumber::record_key("pi", "s"),
                record(&[
                    "previous alignment diagnostic",
                    "pi_alignment_fallback: summary 2 of s: old warning"
                ]),
            ],
        )
        .unwrap();
        assert_eq!(
            build(&db, &source, &list, None).unwrap().alignment_warnings,
            2
        );
        db.execute(
            "UPDATE schema_migrations_meta SET value = ?1",
            [record(&[
                "pi_alignment_fallback: summary 1 of s: retained warning",
            ])],
        )
        .unwrap();
        assert!(matches!(
            build(&db, &source, &list, None),
            Err(Refusal::ListMismatch {
                detail: Cause {
                    cause: ListMismatchCause::PiAlignmentFallback
                },
                ..
            })
        ));
    }

    #[test]
    fn reused_numbering_errors_keep_their_wire_cause() {
        for (error, expected) in [
            (
                "ordinal_unanchored: shifted",
                ListMismatchCause::OrdinalUnanchored,
            ),
            (
                "renumber_conflict: stored move",
                ListMismatchCause::RenumberConflict,
            ),
            (
                "invalid_messages: duplicate",
                ListMismatchCause::InvalidMessages,
            ),
            (
                "invalid_messages: the list must end at the newest message",
                ListMismatchCause::NotAtNewest,
            ),
            (
                "order_differs: converted order",
                ListMismatchCause::OrderDiffers,
            ),
            (
                "added_row_first: no owner",
                ListMismatchCause::AddedRowFirst,
            ),
            (
                "ordinal_unmapped: no row",
                ListMismatchCause::OrdinalUnmapped,
            ),
        ] {
            let Refusal::ListMismatch { detail, .. } = numbering_error(error.into()) else {
                panic!("expected list_mismatch for {error}");
            };
            assert_eq!(detail.cause, expected, "{error}");
        }
    }
}

#[cfg(test)]
#[path = "positions_gap_tests.rs"]
mod gap_tests;

#[cfg(test)]
#[path = "positions_history_tests.rs"]
mod history_tests;

#[cfg(test)]
#[path = "positions_corpus_tests.rs"]
mod corpus_tests;
