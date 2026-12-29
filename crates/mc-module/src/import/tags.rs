//! Validate the installed list's tag numbers and map legacy tag addresses.

use std::collections::HashSet;

use rusqlite::{params, Connection};

use super::harness_map::stored_harnesses;
use super::positions::{mismatch, Positions};
use super::wire::{
    Cause, ListMismatchCause, NotFoundDetail, NumbersMismatchDetail, Refusal, Source,
    StoreUnavailableCause,
};
use crate::move_renumber::HostMessage;

type RowNumbers = Vec<Option<u64>>;

/// A read-only plan shared by chat copy, first-view construction and run.
/// Copy only `resolved` entries with a new number. A matched part without a
/// number leaves its old tag unresolved, but can still be edited by native id.
/// Run uses the checkpoint and counts directly in its durable state and reply.
#[derive(Debug)]
pub struct TagPlan {
    pub floor: u64,
    pub tag_checkpoint: u64,
    pub tags_left_out: u64,
    pub tags_unresolved: u64,
    pub resolved: Vec<ResolvedTag>,
}

impl TagPlan {
    /// Do not copy a legacy drop as applied when the runner cannot address
    /// its part. A queued drop has the same requirement as an applied one.
    pub(crate) fn leave_unaddressable_drops(
        &mut self,
        positions: &Positions<'_>,
        queued: &HashSet<i64>,
    ) {
        self.resolved.retain(|tag| {
            let part = &positions.rows[tag.row].parts[tag.part];
            let omitted =
                part.view_id().is_none() && (tag.drop.is_some() || queued.contains(&tag.id));
            if omitted && tag.number.is_some() {
                self.tags_unresolved += 1;
            }
            !omitted
        });
    }
}

#[derive(Debug)]
pub struct ResolvedTag {
    /// The original SQLite `tags.id`, not the tag number in `pending_ops.tag_id`.
    pub id: i64,
    pub harness: &'static str,
    /// Index into `Positions::rows`, not a runner or plugin ordinal.
    pub row: usize,
    /// Index into that row's `parts`.
    pub part: usize,
    pub number: Option<u64>,
    pub(crate) drop: Option<LegacyDrop>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum LegacyDrop {
    Full,
    Placeholder,
}

/// Resolve against positions built from the same private snapshot and source.
/// An absent legacy store contributes no tags or floor.
pub fn build(
    snapshot: Option<&Connection>,
    source: &Source,
    positions: &Positions<'_>,
    request_floor: u64,
) -> Result<TagPlan, Refusal> {
    build_with_prefix(snapshot, source, positions, request_floor, None)
}

pub(crate) fn build_with_prefix(
    snapshot: Option<&Connection>,
    source: &Source,
    positions: &Positions<'_>,
    request_floor: u64,
    prefix: Option<(usize, u64)>,
) -> Result<TagPlan, Refusal> {
    let harnesses = stored_harnesses(&source.harness).ok_or_else(|| Refusal::NotFound {
        message: "The source harness is not supported for import.".into(),
        detail: NotFoundDetail {
            harness: source.harness.clone(),
        },
    })?;
    let floor = match snapshot {
        Some(db) => request_floor.max(highest_tag(db, &source.session).map_err(snapshot_error)?),
        None => request_floor,
    };
    let (numbers, tag_checkpoint) = validate_numbers(
        positions,
        prefix.map_or(floor, |(_, checkpoint)| checkpoint),
    )?;
    let mut plan = TagPlan {
        floor,
        tag_checkpoint,
        tags_left_out: 0,
        tags_unresolved: 0,
        resolved: Vec::new(),
    };
    if let Some(db) = snapshot {
        let harnesses =
            last_writer_first(db, &source.session, harnesses).map_err(snapshot_error)?;
        resolve(
            db,
            source,
            &harnesses,
            positions,
            &numbers,
            prefix.map_or(0, |(rows, _)| rows),
            &mut plan,
        )
        .map_err(snapshot_error)?;
    }
    Ok(plan)
}

/// The names the plugin saved the chat's tags under, the one that tagged last
/// first. Its tags say what was dropped in the end. That can be OpenCode 1,
/// when the person went back to it after OpenCode 2 had converted the chat.
fn last_writer_first(
    db: &Connection,
    session: &str,
    harnesses: &[&'static str],
) -> rusqlite::Result<Vec<&'static str>> {
    let mut newest = db.prepare_cached(
        "SELECT coalesce(max(tag_number), 0) FROM tags WHERE session_id = ?1 AND harness = ?2",
    )?;
    let mut found = harnesses
        .iter()
        .map(|&harness| {
            let number: i64 = newest.query_row([session, harness], |row| row.get(0))?;
            Ok((harness, number))
        })
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // Stable, so names without tags keep the harness map's order.
    found.sort_by_key(|&(_, number)| std::cmp::Reverse(number));
    Ok(found.into_iter().map(|(harness, _)| harness).collect())
}

pub(crate) fn highest_tag(db: &Connection, session: &str) -> rusqlite::Result<u64> {
    // The number namespace is session-wide, even when payload ownership isn't.
    db.query_row(
        "SELECT coalesce(max(tag_number), 0) FROM tags WHERE session_id = ?1",
        [session],
        |row| row.get::<_, i64>(0).map(|number| number.max(0) as u64),
    )
}

fn validate_numbers(
    positions: &Positions<'_>,
    floor: u64,
) -> Result<(Vec<RowNumbers>, u64), Refusal> {
    let mut seen = HashSet::new();
    let mut part_keys = HashSet::new();
    let mut edit_ids = HashSet::new();
    let mut source_positions = HashSet::new();
    let mut call_ids = HashSet::new();
    let mut numbers = Vec::with_capacity(positions.rows.len());
    let mut highest = floor;
    for row in positions.rows {
        let parts = row.parts_with_source_positions().ok_or_else(|| {
            mismatch(
                ListMismatchCause::InvalidMessages,
                "A source part map does not cover every destination part.",
            )
        })?;
        part_keys.clear();
        edit_ids.clear();
        source_positions.clear();
        call_ids.clear();
        for (source_position, part) in parts {
            if !part_keys.insert(part.part.as_str())
                || part.view_id().is_some_and(|id| !edit_ids.insert(id))
                || source_position.is_some_and(|position| !source_positions.insert(position))
            {
                return Err(numbers_mismatch(floor, "A list row repeats a part."));
            }
            if is_tool_call(&part.kind)
                && part
                    .call_id
                    .as_deref()
                    .is_some_and(|id| !call_ids.insert(id))
            {
                return Err(mismatch(
                    ListMismatchCause::InvalidMessages,
                    "A list row repeats a tool call id.",
                ));
            }
        }
        let mut row_numbers = vec![None; row.parts.len()];
        for assigned in &row.numbers {
            if assigned.number <= floor {
                return Err(numbers_mismatch(
                    floor,
                    "A list number is at or below the tag floor.",
                ));
            }
            let slot = row_numbers.get_mut(assigned.part).ok_or_else(|| {
                numbers_mismatch(floor, "A list number refers to a part that is not present.")
            })?;
            if slot.replace(assigned.number).is_some() {
                return Err(numbers_mismatch(floor, "A list row numbers a part twice."));
            }
            if !seen.insert(assigned.number) {
                return Err(numbers_mismatch(floor, "The list uses a tag number twice."));
            }
            highest = highest.max(assigned.number);
        }
        numbers.push(row_numbers);
    }
    Ok((numbers, highest))
}

fn numbers_mismatch(floor: u64, message: &str) -> Refusal {
    Refusal::NumbersMismatch {
        message: message.into(),
        detail: NumbersMismatchDetail { floor },
    }
}

fn resolve(
    db: &Connection,
    source: &Source,
    harnesses: &[&'static str],
    positions: &Positions<'_>,
    numbers: &[RowNumbers],
    covered_rows: usize,
    plan: &mut TagPlan,
) -> rusqlite::Result<()> {
    let mut stmt = db.prepare_cached(
        "SELECT id, type, message_id, tool_owner_message_id, status, drop_mode FROM tags
         WHERE session_id = ?1 AND harness = ?2 ORDER BY id",
    )?;
    let mut claimed = HashSet::new();
    let text_ordinals = matches!(source.harness.as_str(), "pi" | "oh-my-pi");
    // The winners come first. Claim even unnumbered parts so a losing legacy
    // tag cannot override the winning row's drop state.
    for &harness in harnesses {
        let mut tags = stmt.query(params![source.session, harness])?;
        while let Some(tag) = tags.next()? {
            let kind: Option<String> = tag.get(1)?;
            let key: Option<String> = tag.get(2)?;
            let tool_owner: Option<String> = tag.get(3)?;
            let (owner, address) = address(
                kind.as_deref(),
                key.as_deref(),
                tool_owner.as_deref(),
                text_ordinals,
            );
            let Some(row) = owner.and_then(|owner| positions.row_for(owner)) else {
                plan.tags_left_out += 1;
                continue;
            };
            if row < covered_rows {
                continue;
            }
            let Some(part) = find_part(&positions.rows[row], address) else {
                plan.tags_unresolved += 1;
                continue;
            };
            let number = numbers[row][part];
            if !claimed.insert((row, part)) {
                plan.tags_left_out += 1;
                continue;
            }
            if number.is_none() {
                plan.tags_unresolved += 1;
            }
            let drop = if tag.get::<_, Option<String>>(4)?.as_deref() == Some("dropped") {
                match tag.get::<_, Option<String>>(5)?.as_deref() {
                    Some("truncated" | "skeleton_real" | "edit_marker") => {
                        Some(LegacyDrop::Placeholder)
                    }
                    _ => Some(LegacyDrop::Full),
                }
            } else {
                None
            };
            plan.resolved.push(ResolvedTag {
                id: tag.get(0)?,
                harness,
                row,
                part,
                number,
                drop,
            });
        }
    }
    Ok(())
}

enum PartAddress<'a> {
    Call(&'a str),
    Position(usize),
    TextOrdinal(usize),
}

fn address<'a>(
    kind: Option<&str>,
    key: Option<&'a str>,
    tool_owner: Option<&'a str>,
    text_ordinals: bool,
) -> (Option<&'a str>, Option<PartAddress<'a>>) {
    if kind == Some("tool") {
        let composite = key.and_then(|key| key.split_once('\0'));
        let owner = tool_owner.or(composite.map(|(owner, _)| owner));
        let call = composite.map(|(_, call)| call).or(key);
        (owner, call.map(PartAddress::Call))
    } else {
        let Some((owner, suffix)) = key.and_then(|key| key.rsplit_once(':')) else {
            return (key, None);
        };
        let index = |digits: &str| {
            digits
                .bytes()
                .all(|byte| byte.is_ascii_digit())
                .then(|| digits.parse().ok())
                .flatten()
        };
        let address = if let Some(digits) = suffix.strip_prefix('p') {
            index(digits).map(if text_ordinals {
                PartAddress::TextOrdinal
            } else {
                PartAddress::Position
            })
        } else {
            suffix
                .strip_prefix("file")
                .and_then(index)
                .map(PartAddress::Position)
        };
        (Some(owner), address)
    }
}

fn find_part(row: &HostMessage, address: Option<PartAddress<'_>>) -> Option<usize> {
    match address? {
        // The owner message and call id identify a tool even when the host
        // cannot prove where its part sat in the old draft.
        PartAddress::Call(call) => row
            .parts
            .iter()
            .position(|part| is_tool_call(&part.kind) && part.call_id.as_deref() == Some(call)),
        PartAddress::Position(position) => row
            .parts_with_source_positions()?
            .position(|(source_position, _)| source_position == Some(position)),
        PartAddress::TextOrdinal(ordinal) => {
            // Pi only tagged text in user and assistant messages. Empty or
            // omitted text blocks can shift the ordinal of every later part.
            if !row.pi.as_ref().is_some_and(|pi| {
                pi.kind == "message" && matches!(pi.role.as_deref(), Some("user" | "assistant"))
            }) {
                return None;
            }
            let mut matches = row
                .parts
                .iter()
                .enumerate()
                .filter(|(_, part)| part.kind == "text" && part.text_ordinal == Some(ordinal));
            let (index, _) = matches.next()?;
            matches.next().is_none().then_some(index)
        }
    }
}

fn is_tool_call(kind: &str) -> bool {
    kind == "tool_call"
}

fn snapshot_error(error: rusqlite::Error) -> Refusal {
    Refusal::StoreUnavailable {
        message: format!("Could not read the import snapshot's tags: {error}"),
        detail: Cause {
            cause: StoreUnavailableCause::SnapshotFailed,
        },
    }
}
