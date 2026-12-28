use super::*;
use crate::move_in::closed::{sources, Closed, QueuedDrops, SealedThrough};
use cortexkit_role_compaction::{part::PartBody, read::Role, view::EditOp};
use std::collections::{HashMap, HashSet};

pub(super) struct SourceView {
    pub runner: String,
    pub cut: u64,
    pub queued: QueuedDrops,
}

impl RunnerMove<'_> {
    pub(super) fn check_closed(
        &self,
        conn: &Connection,
        store: &Store,
        sealed: &Sealed,
    ) -> Result<SourceView, String> {
        let closed = &sealed.closed;
        let mismatch = || {
            "view_mismatch: expected the newest view the source runner reported applying".to_owned()
        };
        if sealed.has_view && (!closed.view.verify() || closed.view.version == 0) {
            return Err(mismatch());
        }
        let key = self.source_state(store)?.ok_or_else(mismatch)?;
        let mut state = store
            .read_state(&key)
            .map_err(state_unread)?
            .ok_or_else(mismatch)?;
        // A freeze applies the newest view the runner accepted, and an idle
        // chat sends no notice that would report it. When the list states a
        // view this module handed over, the runner applies that view, and
        // the cut and the queued drops are those it left.
        if state.unconfirmed.iter().any(|offer| {
            offer.view.version == closed.view.version && offer.view.checksum == closed.view.checksum
        }) {
            state.newest_applied = closed.view.version;
        }
        if state.newest_applied != closed.view.version {
            return Err(mismatch());
        }
        let (cut, queued) = state.move_frozen_state();
        let cut = if sealed.has_view { cut.unwrap_or(0) } else { 0 };
        let through = closed.through();
        if through > cut {
            return Err(format!(
                "border_past_cut: border {through} is past the source cut {cut}"
            ));
        }
        let stored = source_name(conn, (self.source, self.session_id), true)?;
        match (&closed.border, &state.move_floor) {
            (Some(border), _) => {
                self.check_border(conn, store, (&key, &state), &stored, closed, border)?
            }
            (None, Some(floor)) => {
                return Err(format!(
                    "border_mismatch: the chat has closed messages through {}, but the list names no border",
                    floor.ordinal
                ))
            }
            (None, None) => {}
        }
        if closed.kept.is_empty() {
            return Err("first_view_invalid: no destination message after the border".into());
        }
        stored_rows::check_tag_floor(conn, &stored, self.request.list_tag_floor())?;
        let edited = closed
            .view
            .edits
            .iter()
            .filter_map(|edit| match &edit.op {
                EditOp::Drop { mid, .. } | EditOp::Replace { mid, .. } => Some(mid.as_str()),
                _ => None,
            })
            .chain(queued.iter().map(|(mid, _)| mid.as_str()));
        stored_rows::check_source_ids(
            conn,
            &stored,
            store.message_numbers_after(&key, through)?,
            (through, cut),
            closed
                .kept
                .iter()
                .flat_map(sources)
                .map(|message| (message.ordinal, message.mid.as_str())),
            edited,
        )?;
        let stated_cut = closed
            .view
            .edits
            .iter()
            .filter_map(|edit| match &edit.op {
                EditOp::Cut { through } => Some(through.as_str()),
                _ => None,
            })
            .next_back();
        let cut_mid = if cut == through {
            closed.border_cut().map(|(_, mid)| mid)
        } else {
            closed
                .kept
                .iter()
                .flat_map(sources)
                .find(|message| message.ordinal == cut)
                .map(|message| message.mid.as_str())
        };
        // Without a border nothing is closed, and neither side has a cut.
        if stated_cut != cut_mid || (cut_mid.is_none() && cut > 0) {
            return Err(mismatch());
        }
        Ok(SourceView {
            runner: key.runner,
            cut,
            queued,
        })
    }

    /// The border names a message that the stored rows know by the same number
    /// and id, and no closed message comes again in the list.
    fn check_border(
        &self,
        conn: &Connection,
        store: &Store,
        (key, state): (&SessionRef, &crate::store::Durable),
        stored: &crate::storage_name::StorageName,
        closed: &Closed,
        border: &SealedThrough,
    ) -> Result<(), String> {
        let ordinal =
            crate::store::bind_unsigned(border.ordinal).map_err(|error| error.to_string())?;
        // Rows the indexer has yet to clean up can hold other messages at the
        // border's number.
        let through =
            crate::storage_name::clean_through(conn, stored).map_err(|error| error.to_string())?;
        let stored_mismatch: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM compartments WHERE session_id=?1 AND harness=?2 AND
                        ((start_message=?3 AND start_message_id IS NOT ?4) OR
                         (end_message=?3 AND end_message_id IS NOT ?4)))
                 OR EXISTS(SELECT 1 FROM message_history_source WHERE session_id=?5 AND harness=?6
                          AND message_ordinal=?3 AND ?3<=?7 AND message_id IS NOT ?4)
                 OR EXISTS(SELECT 1 FROM message_fts_rowid_map m
                           JOIN message_history_fts f ON f.rowid=m.fts_rowid AND f.session_id=m.session_id
                           WHERE m.session_id=?5 AND m.message_ordinal=?3 AND ?3<=?7 AND f.message_id IS NOT ?4)",
            params![self.session_id, self.source, ordinal, border.mid, stored.id(), stored.harness(), through], |row| row.get(0),
        ).map_err(|error| error.to_string())?;
        if stored_mismatch
            || store.move_border_differs(key, border.ordinal, &border.mid)?
            || state.summary_witness.as_ref().is_some_and(|witness| {
                (witness.cut_ordinal == border.ordinal && witness.cut_mid != border.mid)
                    || (witness.next_ordinal == border.ordinal && witness.next_mid != border.mid)
            })
        {
            return Err(format!(
                "border_mismatch: a stored row at {} does not name {}",
                border.ordinal, border.mid
            ));
        }
        let mut lookup = conn
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM message_history_source
            WHERE session_id=?1 AND harness=?2 AND message_id=?3 AND message_ordinal<=?4)",
            )
            .map_err(|error| error.to_string())?;
        let mut seen = HashSet::new();
        for mid in closed.kept.iter().flat_map(|row| {
            std::iter::once(row.entry.mid.as_str())
                .chain(sources(row).iter().map(|message| message.mid.as_str()))
        }) {
            if seen.insert(mid)
                && (mid == border.mid
                    || lookup
                        .query_row(
                            params![stored.id(), stored.harness(), mid, ordinal.min(through)],
                            |row| row.get::<_, bool>(0),
                        )
                        .map_err(|error| error.to_string())?)
            {
                return Err(format!(
                    "message_id_repeated: message {mid} already belongs to closed history"
                ));
            }
        }
        Ok(())
    }
}

/// The last destination entry that holds only messages through `through`, and
/// that a cut may end on; the border when none after it does.
fn last_whole_entry(closed: &Closed, through: u64, rows: usize) -> Option<(u64, &str)> {
    let covered = closed
        .kept
        .iter()
        .take(rows)
        .take_while(|row| !sources(row).iter().any(|message| message.ordinal > through))
        .count();
    let whole = avoid_split_tool(closed, covered);
    // Entries that the destination added hold nothing a summary covers. In a
    // chat without closed history, a cut over them alone would hide them for
    // no reason.
    let hides_history = closed.border.is_some()
        || closed.kept[..whole]
            .iter()
            .any(|row| !sources(row).is_empty());
    match whole.checked_sub(1).filter(|_| hides_history) {
        Some(index) => {
            let entry = &closed.kept[index].entry;
            Some((entry.ordinal, entry.mid.as_str()))
        }
        None => closed.border_cut(),
    }
}

/// The last entry that the chat's summaries may claim, or none when it has no
/// summary after the border.
pub(super) fn summary_limit(
    conn: &Connection,
    (harness, session): (&str, &str),
    closed: &Closed,
) -> Result<Option<u64>, String> {
    let through: Option<i64> = conn
        .query_row(
            "SELECT MAX(end_message) FROM compartments WHERE session_id=?1 AND harness=?2",
            params![session, harness],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    Ok(through
        .and_then(|through| u64::try_from(through).ok())
        .filter(|through| *through > closed.through())
        .map(|through| {
            last_whole_entry(closed, through, closed.kept.len()).map_or(0, |entry| entry.0)
        }))
}

/// Extend coverage only through consecutive written summaries. A merged
/// entry is safe to cut only if all of its source messages are covered.
pub(super) fn first_cut<'a>(
    conn: &Connection,
    source: (&str, &str),
    closed: &'a Closed,
    applied: u64,
) -> Result<Option<(u64, &'a str)>, String> {
    let mut covered = applied;
    let mut statement = conn
        .prepare(
            "SELECT start_message,end_message FROM compartments WHERE harness=?1 AND session_id=?2
         AND start_message>0 AND end_message>?3 ORDER BY start_message",
        )
        .map_err(|error| error.to_string())?;
    let summaries = statement
        .query_map(
            params![
                source.0,
                source.1,
                crate::store::bind_unsigned(applied).map_err(|error| error.to_string())?
            ],
            |row| {
                Ok((
                    crate::store::read_unsigned::<u64>(row, 0)?,
                    crate::store::read_unsigned::<u64>(row, 1)?,
                ))
            },
        )
        .map_err(|error| error.to_string())?;
    for range in summaries {
        let (start, end) = range.map_err(|error| error.to_string())?;
        if start > covered.saturating_add(1) {
            break;
        }
        covered = covered.max(end);
    }
    Ok(last_whole_entry(
        closed,
        covered,
        before_the_last_turn(closed),
    ))
}

/// How many rows a first cut may take at most. The message the next request
/// ends on stays visible even when a summary covers it, because the runner
/// refuses a view without it (compaction contract, PR6). A system note or a
/// row that shows nothing can stand after that message and doesn't replace it.
fn before_the_last_turn(closed: &Closed) -> usize {
    use crate::neutral::has_carried_parts;
    let rows = &closed.kept;
    rows.iter()
        .rposition(|row| row.entry.role != Role::System && has_carried_parts(&row.entry))
        .or_else(|| rows.iter().rposition(|row| has_carried_parts(&row.entry)))
        .unwrap_or(rows.len().saturating_sub(1))
}

fn avoid_split_tool(closed: &Closed, mut cut: usize) -> usize {
    if cut == 0 {
        return cut;
    }
    let mut first_tool = HashMap::new();
    for (index, row) in closed.kept.iter().enumerate().take(cut) {
        let tool_ids: HashSet<_> = row
            .entry
            .parts
            .iter()
            .filter(|part| matches!(part.body, PartBody::Tool(_)))
            .map(|part| part.id.as_str())
            .collect();
        for source in sources(row) {
            if source
                .parts
                .iter()
                .flat_map(|part| &part.to)
                .any(|id| tool_ids.contains(id.as_str()))
            {
                first_tool.entry(source.ordinal).or_insert(index);
            }
        }
    }
    // A results-only continuation can extend any call of the same source
    // message. Backing up before that call can expose another continuation;
    // scan each newly exposed result row once.
    let mut scanned = closed.kept.len();
    while cut < scanned {
        let from = cut;
        for (index, row) in closed.kept.iter().enumerate().take(scanned).skip(from) {
            // Only the first source can repeat across rows. A newly seen
            // source with no compact parts does not stand for a tool result.
            if let Some(source) = sources(row)
                .first()
                .filter(|source| source.parts.is_empty())
            {
                if let Some(&tool) = first_tool
                    .get(&source.ordinal)
                    .filter(|&&tool| tool < index)
                {
                    cut = cut.min(tool);
                }
            }
        }
        scanned = from;
    }
    cut
}
