use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::{read_db, Pair, Result};
use crate::rehearsal_test_support::guarded_copy;

const DEFAULT_SEED: u64 = 1207;
const MAX_CANDIDATES: usize = 10;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Name {
    pub harness: String,
    pub session: String,
}

impl Name {
    pub(super) fn new(harness: &str, session: &str) -> Self {
        Self {
            harness: harness.into(),
            session: session.into(),
        }
    }

    pub(super) fn short(&self) -> String {
        format!("{:x}", Sha256::digest(self.session.as_bytes()))[..12].to_owned()
    }
}

pub(super) enum Select {
    Chats(Vec<Name>),
    Pick(usize, u64),
}

impl Select {
    pub(super) fn from_env() -> Result<Self> {
        let env = |name| std::env::var(name).ok();
        match (env("MC_SWITCH_CHATS"), env("MC_SWITCH_PICK")) {
            (Some(chats), None) => {
                let mut names = BTreeSet::new();
                for chat in chats.split(',') {
                    let (harness, id) = chat
                        .split_once(':')
                        .ok_or("expected <harness>:<session id>")?;
                    if harness.trim().is_empty() || id.trim().is_empty() {
                        return Err("expected <harness>:<session id>".into());
                    }
                    names.insert(Name::new(harness.trim(), id.trim()));
                }
                Ok(Self::Chats(names.into_iter().collect()))
            }
            (None, Some(pick)) => {
                let n = pick
                    .parse()
                    .ok()
                    .filter(|n| (1..=MAX_CANDIDATES).contains(n))
                    .ok_or("MC_SWITCH_PICK must be from 1 through 10")?;
                let seed = env("MC_SWITCH_SEED")
                    .map(|raw| raw.parse())
                    .transpose()
                    .map_err(|_| "MC_SWITCH_SEED must be a u64")?
                    .unwrap_or(DEFAULT_SEED);
                Ok(Self::Pick(n, seed))
            }
            _ => Err("set exactly one of MC_SWITCH_CHATS or MC_SWITCH_PICK".into()),
        }
    }
}

#[derive(Default, Serialize)]
pub(super) struct Census {
    pub total: usize,
    pub eligible: usize,
    pub adjacent_summary_end: usize,
    pub dead_boundary: usize,
    pub skips: BTreeMap<&'static str, usize>,
}

pub(super) struct Chat {
    pub name: Name,
    pub messages: u64,
    pub runner: std::result::Result<String, &'static str>,
}

pub(super) fn census(pair: &Pair) -> Result<(BTreeMap<Name, Chat>, BTreeMap<String, Census>)> {
    let c = read_db(&pair.context)?;
    let s = read_db(&pair.sessions)?;
    let mut names: BTreeSet<Name> = names(&s, "SELECT DISTINCT harness,session FROM sessions")?;
    names.extend(self::names(
        &c,
        "SELECT harness,session_id FROM session_projects
                                  UNION SELECT harness,session_id FROM session_meta
                                  UNION SELECT harness,session_id FROM message_history_index
                                  UNION SELECT harness,session FROM session_agent",
    )?);
    let mut counts = c.prepare(
        "SELECT harness,session_id,COUNT(*),MIN(message_ordinal),MAX(message_ordinal),
                COUNT(DISTINCT message_ordinal),COUNT(DISTINCT message_id),
                COUNT(CASE WHEN message_id IS NOT NULL AND length(message_id)>0 THEN 1 END)
           FROM message_history_source GROUP BY harness,session_id",
    )?;
    let summaries: BTreeMap<_, _> = counts
        .query_map([], |r| {
            Ok((
                Name {
                    harness: r.get(0)?,
                    session: r.get(1)?,
                },
                [
                    r.get::<_, i64>(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                ],
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    names.extend(summaries.keys().cloned());
    // Use observed source coordinates, not summary endpoints as evidence
    // for themselves. Count each chat once even if several summaries match.
    let adjacent = self::names(
        &c,
        "SELECT DISTINCT c.harness,c.session_id FROM compartments c
        WHERE c.end_message > 1 AND c.end_message_id IS NOT NULL AND c.end_message_id <> ''
          AND EXISTS (SELECT 1 FROM message_history_source m WHERE m.harness=c.harness
                       AND m.session_id=c.session_id AND m.message_id=c.end_message_id
                       AND m.message_ordinal=c.end_message-1)",
    )?;
    names.extend(adjacent.iter().cloned());
    let dead_boundaries = dead_boundary_chats(&c)?;
    let mut holders = BTreeMap::<String, usize>::new();
    for name in &names {
        *holders.entry(name.session.clone()).or_default() += 1;
    }
    let mut groups = BTreeMap::<String, Census>::new();
    let mut chats = BTreeMap::new();
    for name in names {
        let [count, first, last, ordinals, ids, nonempty] =
            summaries.get(&name).copied().unwrap_or_default();
        let runner = if count == 0 {
            Err("no_rows")
        } else if (first, last, ordinals, ids, nonempty) != (1, count, count, count, count) {
            Err("gap")
        } else if holders[&name.session] != 1 {
            // Message full-text search is keyed by the session id alone.
            // An id shared by two harnesses cannot identify one chat's rows.
            Err("tip_disagrees")
        } else if let Some(runner) = verified_tip(&c, &s, &name, last as u64)? {
            Ok(runner)
        } else {
            Err("tip_disagrees")
        };
        let group = groups.entry(name.harness.clone()).or_default();
        group.total += 1;
        group.adjacent_summary_end += usize::from(adjacent.contains(&name));
        match runner {
            Ok(_) => {
                group.eligible += 1;
                group.dead_boundary += usize::from(dead_boundaries.contains(&name));
            }
            Err(reason) => *group.skips.entry(reason).or_default() += 1,
        }
        chats.insert(
            name.clone(),
            Chat {
                name,
                messages: count as u64,
                runner,
            },
        );
    }
    Ok((chats, groups))
}

fn dead_boundary_chats(conn: &Connection) -> rusqlite::Result<BTreeSet<Name>> {
    // The synthetic transcript is the verified, gapless source index. A missing
    // ID is evidence only when the opposite endpoint and facing neighbour are exact.
    names(
        conn,
        "WITH boundaries AS (
            SELECT c.harness,c.session_id,
                   CASE WHEN n.sequence < c.sequence THEN c.start_message_id ELSE c.end_message_id END AS stale_id,
                   CASE WHEN n.sequence < c.sequence THEN c.end_message_id ELSE c.start_message_id END AS opposite_id,
                   CASE WHEN n.sequence < c.sequence THEN c.end_message ELSE c.start_message END AS opposite_ordinal,
                   CASE WHEN n.sequence < c.sequence THEN n.end_message_id ELSE n.start_message_id END AS facing_id,
                   CASE WHEN n.sequence < c.sequence THEN n.end_message ELSE n.start_message END AS facing_ordinal
              FROM compartments c JOIN compartments n
                ON n.harness=c.harness AND n.session_id=c.session_id AND n.sequence IN (c.sequence-1,c.sequence+1)
             WHERE c.start_message > 0 AND c.end_message >= c.start_message
               AND ((n.sequence=c.sequence-1 AND n.end_message=c.start_message-1)
                 OR (n.sequence=c.sequence+1 AND n.start_message=c.end_message+1))
        )
        SELECT DISTINCT b.harness,b.session_id FROM boundaries b
          JOIN message_history_source own ON own.harness=b.harness AND own.session_id=b.session_id
               AND own.message_id=b.opposite_id AND own.message_ordinal=b.opposite_ordinal
          JOIN message_history_source facing ON facing.harness=b.harness AND facing.session_id=b.session_id
               AND facing.message_id=b.facing_id AND facing.message_ordinal=b.facing_ordinal
         WHERE b.stale_id <> ''
           AND NOT EXISTS (SELECT 1 FROM message_history_source m WHERE m.harness=b.harness
                           AND m.session_id=b.session_id AND m.message_id=b.stale_id)",
    )
}

fn names(conn: &Connection, sql: &str) -> rusqlite::Result<BTreeSet<Name>> {
    let mut query = conn.prepare(sql)?;
    let rows = query.query_map([], |r| {
        Ok(Name {
            harness: r.get(0)?,
            session: r.get(1)?,
        })
    })?;
    rows.collect()
}

/// A durable runner key and an independently saved app-index tip must agree
/// with the search coordinates. A newer app checkpoint makes a tip stale.
fn verified_tip(c: &Connection, s: &Connection, name: &Name, last: u64) -> Result<Option<String>> {
    let rows = crate::store::chat_rows::Table::Sessions.select("r.runner");
    let mut query = s.prepare_cached(&(rows + " ORDER BY r.runner LIMIT 2"))?;
    let mut rows = query.query(params![name.harness, name.session])?;
    let Some(first) = rows.next()? else {
        return Ok(None);
    };
    let runner: String = first.get(0)?;
    if runner.is_empty() || rows.next()?.is_some() {
        return Ok(None);
    }
    let mut query = s.prepare_cached(
        "SELECT ordinal,message_id FROM app_read_message_index WHERE runner=?1 AND harness=?2 AND session=?3 ORDER BY ordinal DESC LIMIT 2",
    )?;
    let mut rows = query.query(params![runner, name.harness, name.session])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let (ordinal, mid) = (
        crate::store::read_unsigned::<u64>(row, 0)?,
        row.get::<_, String>(1)?,
    );
    if ordinal != last
        || rows
            .next()?
            .map(|row| crate::store::read_unsigned::<u64>(row, 0))
            .transpose()?
            == Some(last)
    {
        return Ok(None);
    }
    let tip: String = c.prepare_cached("SELECT message_id FROM message_history_source WHERE harness=?1 AND session_id=?2 AND message_ordinal=?3")?
        .query_row(params![name.harness, name.session, last as i64], |row| row.get(0))?;
    let checkpoint: Option<String> = s
        .prepare_cached(
            "SELECT header FROM app_read_headers WHERE runner=?1 AND harness=?2 AND session=?3",
        )?
        .query_row(params![runner, name.harness, name.session], |row| {
            row.get(0)
        })
        .optional()?;
    if let Some(raw) = checkpoint {
        let header: serde_json::Value =
            serde_json::from_str(&raw).map_err(|_| "unreadable saved app header")?;
        if header["newest"].as_u64() != Some(last) {
            return Ok(None);
        }
    }
    Ok((tip == mid).then_some(runner))
}

pub(super) fn coordinates(pair: &Pair, chat: &Chat) -> Result<Vec<(u64, String)>> {
    let c = read_db(&pair.context)?;
    let mut query = c.prepare("SELECT message_ordinal,message_id FROM message_history_source WHERE harness=?1 AND session_id=?2 ORDER BY message_ordinal")?;
    let rows = query.query_map(params![chat.name.harness, chat.name.session], |r| {
        Ok((crate::store::read_unsigned::<u64>(r, 0)?, r.get(1)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub(super) fn picks(chats: &BTreeMap<Name, Chat>, select: Select) -> Vec<&Chat> {
    match select {
        Select::Chats(names) => names.iter().filter_map(|key| chats.get(key)).collect(),
        Select::Pick(n, seed) => {
            let mut groups = BTreeMap::<&str, Vec<&Chat>>::new();
            for chat in chats.values().filter(|chat| chat.runner.is_ok()) {
                groups.entry(&chat.name.harness).or_default().push(chat);
            }
            let mut selected = Vec::new();
            for mut group in groups.into_values() {
                group.sort_by_key(|chat| (std::cmp::Reverse(chat.messages), &chat.name));
                selected.extend(group.drain(..n.min(group.len())));
                // A fixed hash of each distinct name and the seed gives a
                // repeatable shuffle independent of SQLite's scan order.
                group.sort_by_cached_key(|chat| {
                    let mut sha = Sha256::new();
                    sha.update(seed.to_le_bytes());
                    sha.update(chat.name.harness.as_bytes());
                    sha.update([0]);
                    sha.update(chat.name.session.as_bytes());
                    sha.finalize()
                });
                selected.extend(group.into_iter().take(MAX_CANDIDATES.saturating_sub(n)));
            }
            selected
        }
    }
}

pub(super) fn inputs(
    context: &str,
    sessions: &str,
    journal: Option<&str>,
    scratch: &std::path::Path,
    home: &std::path::Path,
) -> Result<Pair> {
    let context = guarded_copy(context, scratch, home)?;
    let sessions = guarded_copy(sessions, scratch, home)?;
    let journal = journal
        .map(|given| guarded_copy(given, scratch, home))
        .transpose()?;
    if context == sessions
        || journal
            .as_ref()
            .is_some_and(|p| *p == context || *p == sessions)
    {
        return Err("input copies must be different files".into());
    }
    Ok(Pair {
        context,
        sessions,
        journal,
    })
}
