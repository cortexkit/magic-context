//! Order eligible memories for the keeper; the session store owns admission
//! to the date's remaining slots and persists the resulting cohorts.

use std::{collections::HashSet, path::Path};

use chrono::NaiveDate;
use rusqlite::{params, Connection};

use super::finalize::KEPT;
use super::gate;
use super::lines::Lines;
use super::mirror::WatchedFile;
use super::session::{self, display, Planned};
use crate::context_db::ContextDb;
use crate::keeper_protect::PROTECTED;
use crate::memory_profile::visibility::Reader;

pub(crate) struct Night<'a> {
    pub(crate) run: &'a str,
    pub(crate) project: &'a str,
    pub(crate) folder: &'a Path,
    pub(crate) date: NaiveDate,
    pub(crate) now: i64,
    pub(crate) lines: &'a Lines,
    pub(crate) reader: &'a Reader,
    /// The categories the pack's keeper task reviews ([`gate::categories`]).
    pub(crate) categories: &'a [String],
}

/// The memories a new pass or a retry may plan, in order. The caller holds the
/// project's pass lock and rechecks open proposals before calling this. Resume
/// already planned cohorts from the session store rather than selecting them
/// again.
pub(crate) fn candidates(db: &ContextDb, night: &Night<'_>) -> Result<Vec<i64>, String> {
    if night.lines.shown.is_empty() {
        return Ok(Vec::new());
    }
    ranked(db, night)
}

/// Plan the pass from its [`candidates`].
pub(crate) fn plan(
    db: &ContextDb,
    night: &Night<'_>,
    candidates: Vec<i64>,
) -> Result<Vec<Planned>, String> {
    if crate::memory_levels::is_reserved_project_key(night.project) {
        return Ok(Vec::new());
    }
    session::reserve(
        db,
        night.run,
        night.project,
        night.folder,
        night.date,
        candidates,
    )
}

/// Both steps at once, for tests of the selection.
#[cfg(test)]
pub(crate) fn choose_and_plan(db: &ContextDb, night: &Night<'_>) -> Result<Vec<Planned>, String> {
    plan(db, night, candidates(db, night)?)
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Class {
    NeverJudged,
    Changed,
    WatchedFile,
    KeeperRewrite,
    Due(String),
}

fn eligible_sql() -> String {
    format!("m.level='project' AND m.owner_id=?1 AND m.status='active'
        AND m.superseded_by_memory_id IS NULL AND (m.expires_at IS NULL OR m.expires_at>?2)
        AND m.category IN (SELECT value FROM json_each(?3))
        AND mc_memory_visible(m.category,m.sensitive,?5)
        AND ({PROTECTED}) IS NOT TRUE
        AND NOT EXISTS (SELECT 1 FROM keeper_proposals p WHERE p.memory_id=m.id AND p.status='open')")
}

/// Recheck the rows a saved plan is about to show. The plan's own slot
/// reservations stay in place until the session shows or releases them.
pub(super) fn eligible_ids(
    conn: &Connection,
    project: &str,
    now: i64,
    ids: &[i64],
    categories: &[String],
    reader: &Reader,
) -> Result<HashSet<i64>, String> {
    let eligibility = eligible_sql();
    let ids = serde_json::to_string(ids).map_err(display)?;
    let categories = serde_json::to_string(categories).map_err(display)?;
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT m.id FROM memories m
             WHERE m.id IN (SELECT value FROM json_each(?4)) AND {eligibility}"
        ))
        .map_err(display)?;
    let rows = stmt
        .query_map(
            params![project, now, categories, ids, reader.sql_arg()],
            |row| row.get(0),
        )
        .map_err(display)?;
    rows.collect::<rusqlite::Result<_>>().map_err(display)
}

struct Candidate {
    id: i64,
    created: Option<i64>,
    last: Option<String>,
    due: Option<String>,
    watches: Option<String>,
    changed: bool,
    kept_until: Option<String>,
}

fn read_candidates(conn: &Connection, night: &Night<'_>) -> Result<Vec<Candidate>, String> {
    let date = night.date.to_string();
    let categories = serde_json::to_string(night.categories).map_err(display)?;
    let eligibility = eligible_sql();
    // A revision rises for much that the review doesn't judge: a new
    // importance, a checked date, a mark for the prompt's picture. Only a text
    // that somebody else wrote since the last verdict makes a memory due
    // early. Each writer of a memory's text records both texts in the history,
    // under the revision before the change.
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT m.id, m.created_at, k.last_verdict, k.next_look_date, k.watched_files_json,
                CASE
                  WHEN k.last_revision IS NULL OR k.last_revision = m.revision THEN 0
                  WHEN k.last_revision = 0 OR k.last_revision > m.revision THEN 1
                  ELSE EXISTS (
                    SELECT 1 FROM memory_history h LEFT JOIN memory_journal j USING (decision_key)
                    WHERE h.memory_id=m.id AND h.revision>=k.last_revision AND h.revision<m.revision
                      AND h.previous_text IS NOT h.after_text
                      AND CASE WHEN json_valid(j.after_json)
                               THEN json_extract(j.after_json,'$.writer') END IS NOT 'dreamer:keeper'
                  )
                END,
                CASE WHEN json_valid(m.metadata_json)
                      AND json_extract(m.metadata_json,'$.{KEPT}.text') = m.normalized_hash
                     THEN json_extract(m.metadata_json,'$.{KEPT}.until') END
           FROM memories m LEFT JOIN keeper_memory_state k
             ON k.memory_id=m.id AND k.project_id=m.owner_id
          WHERE {eligibility}
            AND (k.too_large_revision=m.revision AND k.next_look_date>?4) IS NOT TRUE
            AND NOT EXISTS (SELECT 1 FROM keeper_daily_slots d
                 WHERE d.project_id=?1 AND d.pass_date=?4 AND d.memory_id=m.id)
            AND NOT EXISTS (SELECT 1 FROM keeper_session_memories sm
                 JOIN keeper_sessions s USING (run_id,session_index)
                 JOIN keeper_passes p USING (run_id)
                 WHERE sm.memory_id=m.id AND p.project_id=?1 AND s.status IN ('planned','started')
                   AND (sm.reserved=1 OR sm.shown=1))"
        ))
        .map_err(display)?;
    let rows = stmt
        .query_map(
            params![
                night.project,
                night.now,
                categories,
                date,
                night.reader.sql_arg()
            ],
            |row| {
                Ok(Candidate {
                    id: row.get(0)?,
                    created: row.get(1)?,
                    last: row.get(2)?,
                    due: row.get(3)?,
                    watches: row.get(4)?,
                    changed: row.get(5)?,
                    kept_until: row.get(6)?,
                })
            },
        )
        .map_err(display)?;
    rows.collect::<rusqlite::Result<_>>().map_err(display)
}

fn ranked(db: &ContextDb, night: &Night<'_>) -> Result<Vec<i64>, String> {
    let candidates = db.with_search_reader(|conn, _| read_candidates(conn, night))?;
    let date = night.date.to_string();
    // Hash files outside the store lock so the nightly check does not delay
    // other database users while it reads the worktrees.
    let mut ranked = Vec::new();
    for candidate in candidates {
        // The keeper's own state stays on its computer. An answer comes with
        // the memory, also to a computer that never judged it.
        if !candidate.changed && candidate.kept_until.is_some_and(|until| until > date) {
            continue;
        }
        let class = match candidate.last.as_deref() {
            None => Class::NeverJudged,
            Some(_) if candidate.changed => Class::Changed,
            Some(last) => {
                let raw = candidate.watches.as_deref().unwrap_or("[]");
                let watches: Vec<WatchedFile> = serde_json::from_str(raw).map_err(display)?;
                if !gate::watched_unchanged(&watches, Some(night.lines)) {
                    Class::WatchedFile
                } else if matches!(last, "rewrite" | "shorten") {
                    Class::KeeperRewrite
                } else {
                    let Some(due) = candidate.due.filter(|due| due <= &date) else {
                        continue;
                    };
                    Class::Due(due)
                }
            }
        };
        ranked.push((class, candidate.created, candidate.id));
    }
    ranked.sort_unstable();
    Ok(ranked.into_iter().map(|(_, _, id)| id).collect())
}

#[cfg(test)]
#[path = "select_tests.rs"]
mod tests;
