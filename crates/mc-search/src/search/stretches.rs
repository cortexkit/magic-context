//! Select a mix of history stretches without changing how hits are ranked.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{params, Connection};

use super::{storage_of, Hit, Request, Scope};

#[cfg(test)]
#[path = "stretches_tests.rs"]
mod tests;

type Range = (i64, i64);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Group {
    Summary(Range),
    Uncovered(i64),
}

#[derive(Default)]
pub(super) struct Stretches {
    anchors: BTreeMap<i64, Group>,
}

fn anchor(hit: &Hit) -> Option<i64> {
    match hit {
        Hit::Message(message) => Some(message.number),
        _ => None,
    }
}

fn ranges(conn: &Connection, scope: &Scope, first: i64, last: i64) -> rusqlite::Result<Vec<Range>> {
    let mut statement = conn.prepare_cached(
        "SELECT start_message, end_message FROM compartments
         WHERE session_id = ?1 AND harness = ?2 AND end_message >= ?3 AND start_message <= ?4
           AND (start_message <> 0 OR end_message <> 0)
         ORDER BY start_message, end_message",
    )?;
    let rows = statement.query_map(params![scope.session, scope.harness, first, last], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })?;
    rows.collect()
}

fn containing(ranges: &[Range], ordinal: i64) -> Result<Range, usize> {
    let next = ranges.partition_point(|&(start, _)| start <= ordinal);
    match next.checked_sub(1).map(|previous| ranges[previous]) {
        Some(range) if ordinal <= range.1 => Ok(range),
        _ => Err(next),
    }
}

/// A date filter deliberately aimed inside one stored summary need not mix
/// stretches. Use surrounding indexed messages rather than the summary's
/// creation time, which says when it was written, not what it covers.
fn focused_range(conn: &Connection, scope: &Scope, request: &Request<'_>) -> Option<Range> {
    let dates = request.dates?;
    if dates.from == i64::MIN || dates.to == i64::MAX {
        return None;
    }
    let name = storage_of(conn, scope.harness, scope.session).ok()??;
    let through = crate::storage_name::rows_through(conn, &name).ok()?;
    let bracket = |time: i64, bound: &str, order: &str| {
        conn.prepare_cached(&format!(
            "SELECT map.message_ordinal FROM message_fts_rowid_map map
             WHERE map.session_id = ?1 AND map.message_time_ms > 0 AND map.message_time_ms {bound} ?2
               AND map.message_ordinal <= ?3
               AND NOT EXISTS (SELECT 1 FROM message_history_source src
                   WHERE src.session_id = map.session_id AND src.message_ordinal = map.message_ordinal
                     AND src.harness <> ?4)
             ORDER BY map.message_time_ms {order} LIMIT 1",
        ))
        .ok()?
        .query_row(params![name.id(), time, through, name.harness()], |row| row.get::<_, i64>(0))
        .ok()
    };
    let left = bracket(dates.from, "<=", "DESC")?;
    let right = bracket(dates.to, ">=", "ASC")?;
    let (first, last) = (left.min(right), left.max(right));
    let candidates = ranges(conn, scope, first, last).ok()?;
    containing(&candidates, first)
        .ok()
        .filter(|range| last <= range.1)
}

impl Stretches {
    pub(super) fn for_results(
        conn: &Connection,
        scope: &Scope,
        request: &Request<'_>,
        hits: &[Hit],
        pool: &[Hit],
    ) -> Self {
        if request.limit() <= 2 || super::text::quoted_query(request.query).is_some() {
            return Self::default();
        }
        let anchors: BTreeSet<_> = hits.iter().chain(pool).filter_map(anchor).collect();
        let (Some(&first), Some(&last)) = (anchors.first(), anchors.last()) else {
            return Self::default();
        };
        if focused_range(conn, scope, request).is_some() {
            return Self::default();
        }
        let ranges = ranges(conn, scope, first, last).unwrap_or_default();
        let mut previous: Option<(i64, usize, i64)> = None;
        let anchors = anchors
            .into_iter()
            .map(|ordinal| {
                let group = match containing(&ranges, ordinal) {
                    Ok(range) => Group::Summary(range),
                    Err(gap) => {
                        // Visit uncovered anchors in ordinal order, so the group
                        // does not depend on which hit scored highest.
                        let start = previous
                            .filter(|&(last, same_gap, _)| {
                                same_gap == gap && ordinal.saturating_sub(last) < 20
                            })
                            .map_or(ordinal, |(_, _, start)| start);
                        previous = Some((ordinal, gap, start));
                        Group::Uncovered(start)
                    }
                };
                (ordinal, group)
            })
            .collect();
        Self { anchors }
    }

    pub(super) fn active(&self) -> bool {
        !self.anchors.is_empty()
    }

    pub(super) fn underfills(&self, hits: &[Hit], limit: usize) -> bool {
        self.active() && self.capped(hits.iter()).take(limit).count() < limit.min(hits.len())
    }

    fn capped<T: std::borrow::Borrow<Hit>, I: Iterator<Item = T>>(
        &self,
        hits: I,
    ) -> impl Iterator<Item = T> + use<'_, T, I> {
        let mut counts = BTreeMap::new();
        hits.filter(move |hit| {
            let hit = hit.borrow();
            let group = match hit {
                Hit::Chunk(chunk) if chunk.message_window && !chunk.detached() => self
                    .active()
                    .then_some(Group::Summary((chunk.start, chunk.end))),
                _ => anchor(hit).and_then(|ordinal| self.anchors.get(&ordinal).copied()),
            };
            group.is_none_or(|group| {
                let count = counts.entry(group).or_insert(0);
                *count += 1;
                *count <= 2
            })
        })
    }

    pub(super) fn select(&self, hits: impl IntoIterator<Item = Hit>, limit: usize) -> Vec<Hit> {
        self.capped(hits.into_iter()).take(limit).collect()
    }
}
