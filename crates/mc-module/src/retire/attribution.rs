//! The one-time attribution pass: which agent each session that existed
//! before `session_agent` belongs to.
//!
//! It runs in the background after start, once per store. Its agents are
//! the live ones Entorhinal lists (`agent.fleet_identity`) and every agent
//! id the module's own rows name ([`AGENT_IDS`]), which also finds agents
//! retired before this pass ran: Entorhinal's fleet lists live agents only.
//! For each it reads the agent's sessions (`agent.sessions`, paged) and
//! records those this computer holds rows for. Completion is remembered in
//! the store's metadata under this store's random retire id, so a rollback
//! and upgrade runs it again. Any failure leaves it to run again at
//! the next start; rows it already recorded stay.

use std::collections::BTreeSet;
use std::time::Instant;

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::{params, Connection, OptionalExtension};

use super::rows::{self, Row};
use super::tables::{Scope, DELETED};
use super::wire::{Registry, SESSIONS_PAGES};
use super::{now_ms, on_writer, Host};
use crate::move_batches::quoted;

/// How many sessions one write transaction of the pass records at most.
const INSERTS_PER_TRANSACTION: usize = 256;

/// The metadata key that records the pass finished.
const DONE_KEY: &str = "retire_session_agent_attributed";

/// The columns of the module's rows that name an agent: the writer of a
/// memory, the agent a memory of the agent level belongs to, and the agent
/// whose session an observation came from.
pub(crate) const AGENT_IDS: &str =
    "SELECT source_agent_id FROM memories WHERE source_agent_id IS NOT NULL AND source_agent_id <> ''
     UNION SELECT owner_id FROM memories WHERE level = 'agent' AND owner_id <> ''
     UNION SELECT agent_id FROM memory_observations WHERE agent_id IS NOT NULL AND agent_id <> ''";

/// What a pass did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Stats {
    pub agents: usize,
    pub recorded: usize,
    /// Rows that name no local session, or no runner and not exactly one
    /// session here.
    pub unmatched: usize,
    pub calls: usize,
    pub failed_agents: usize,
}

/// Run the pass unless it already finished for this store. Never fails:
/// what went wrong is logged and the pass runs again at the next start.
pub(crate) async fn run<R: Registry, H: Host>(registry: &R, host: &H) -> Option<Stats> {
    let started = Instant::now();
    match attribute(registry, host).await {
        Ok(None) => None,
        Ok(Some(stats)) => {
            if stats.failed_agents == 0 {
                tracing::info!(
                    agents = stats.agents,
                    sessions = stats.recorded,
                    unmatched_rows = stats.unmatched,
                    entorhinal_calls = stats.calls,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "ck-mc: retire: recorded which agent each stored session belongs to"
                );
            } else {
                tracing::warn!(
                    agents = stats.agents,
                    failed_agents = stats.failed_agents,
                    sessions = stats.recorded,
                    "ck-mc: retire: recording which agent each stored session belongs to did not finish; it runs again at the next start"
                );
            }
            Some(stats)
        }
        Err(error) => {
            tracing::warn!(%error, "ck-mc: retire: recording which agent each stored session belongs to did not finish; it runs again at the next start");
            None
        }
    }
}

async fn attribute<R: Registry, H: Host>(registry: &R, host: &H) -> Result<Option<Stats>, String> {
    let stamp = on_writer(host, |conn| done_stamp(conn).map_err(|e| e.to_string())).await?;
    let Some(stamp) = stamp else {
        return Ok(None);
    };
    let mut stats = Stats::default();
    stats.calls += 1;
    let mut agents: BTreeSet<String> = registry.fleet().await?.into_iter().collect();
    agents.extend(
        on_writer(host, |conn| {
            conn.prepare(AGENT_IDS)
                .and_then(|mut statement| {
                    statement
                        .query_map([], |row| row.get(0))?
                        .collect::<rusqlite::Result<Vec<String>>>()
                })
                .map_err(|e| e.to_string())
        })
        .await?,
    );
    agents.retain(|agent| super::usable_agent(agent));
    stats.agents = agents.len();
    // Which runners hold each session here, read once for the whole pass.
    let runners = host.all_runners()?;
    let runners_of = |harness: &str, session: &str| -> Vec<String> {
        runners
            .get(&(harness.to_owned(), session.to_owned()))
            .map(|runners| runners.iter().cloned().collect())
            .unwrap_or_default()
    };
    for agent in agents {
        let listed = match sessions(registry, &agent, &mut stats.calls).await {
            Ok(listed) => listed,
            Err(error) => {
                tracing::warn!(agent = %agent, %error, "ck-mc: retire: reading an agent's sessions from Entorhinal failed; its sessions are recorded at a later start");
                stats.failed_agents += 1;
                continue;
            }
        };
        let mut candidates = Vec::with_capacity(listed.len());
        let mut context_only = Vec::new();
        let mut unmatched = 0;
        for session in listed {
            // A binding with no local session names nothing to record.
            let (Some(harness), Some(id)) = (session.harness, session.session) else {
                unmatched += 1;
                continue;
            };
            if harness.trim().is_empty() || id.trim().is_empty() {
                unmatched += 1;
                continue;
            }
            let runner = match session.runner {
                // A binding that names an empty runner names no chat.
                Some(runner) if runner.trim().is_empty() => {
                    unmatched += 1;
                    continue;
                }
                Some(runner) => runner,
                // An old row that never recorded its runner: it can be
                // matched only when this computer holds exactly one chat
                // with that harness and id. In `sessions.db` that names its
                // runner; a chat held only in `context.db` (which keys chats
                // by harness and id) is recorded under no runner.
                None => match runners_of(&harness, &id).as_slice() {
                    [runner] => runner.clone(),
                    [] => {
                        context_only.push((harness, id, session.role));
                        continue;
                    }
                    _ => {
                        unmatched += 1;
                        continue;
                    }
                },
            };
            let key = SessionRef::new(runner, harness, id);
            let held_in_sessions_db = runners_of(&key.harness, &key.session).contains(&key.runner);
            candidates.push((
                Row {
                    session: key,
                    agent_id: agent.clone(),
                    role: session.role,
                },
                held_in_sessions_db,
            ));
        }
        if unmatched > 0 {
            tracing::info!(agent = %agent, rows = unmatched, "ck-mc: retire: some of an agent's listed sessions name no local session, or no runner and no single session here; they stay unrecorded");
            stats.unmatched += unmatched;
        }
        let now = now_ms();
        let owner = agent.clone();
        stats.recorded += on_writer(host, move |conn| {
            let tables = holding_tables(conn).map_err(|e| e.to_string())?;
            let mut recorded = 0;
            // A few hundred short inserts per write transaction: one commit
            // per row would cost far more, and one for an agent with many
            // sessions would hold the lock too long.
            for chunk in candidates.chunks(INSERTS_PER_TRANSACTION) {
                let tx = conn.transaction().map_err(|e| e.to_string())?;
                for (row, held) in chunk {
                    let held = *held
                        || holds(&tx, &tables, &row.session.harness, &row.session.session)
                            .map_err(|e| e.to_string())?;
                    if held && rows::insert(&tx, row, now).map_err(|e| e.to_string())? {
                        recorded += 1;
                    }
                }
                tx.commit().map_err(|e| e.to_string())?;
            }
            for chunk in context_only.chunks(INSERTS_PER_TRANSACTION) {
                let tx = conn.transaction().map_err(|e| e.to_string())?;
                for (harness, id, role) in chunk {
                    let held = holds(&tx, &tables, harness, id).map_err(|e| e.to_string())?;
                    if held
                        && rows::insert_context_only(&tx, harness, id, &owner, *role, now)
                            .map_err(|e| e.to_string())?
                    {
                        recorded += 1;
                    }
                }
                tx.commit().map_err(|e| e.to_string())?;
            }
            Ok(recorded)
        })
        .await?;
    }
    if stats.failed_agents == 0 {
        on_writer(host, move |conn| {
            conn.execute(
                "INSERT INTO schema_migrations_meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![DONE_KEY, stamp],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
        })
        .await?;
    }
    Ok(Some(stats))
}

/// Every session Entorhinal lists for `agent`, following its pages to the
/// end, at most [`SESSIONS_PAGES`] of them. A cursor that comes back again
/// fails the agent rather than loop.
async fn sessions<R: Registry>(
    registry: &R,
    agent: &str,
    calls: &mut usize,
) -> Result<Vec<super::wire::ListedSession>, String> {
    let mut found = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen = BTreeSet::new();
    for _ in 0..SESSIONS_PAGES {
        *calls += 1;
        let page = registry.sessions(agent, cursor.as_deref()).await?;
        found.extend(page.sessions);
        match page.next_cursor {
            None => return Ok(found),
            Some(next) => {
                if !seen.insert(next.clone()) {
                    return Err("Entorhinal returned a cursor it returned before".into());
                }
                cursor = Some(next);
            }
        }
    }
    Err(format!(
        "the agent has more than {SESSIONS_PAGES} pages of sessions"
    ))
}

/// The value the pass's completion is recorded with, or `None` when it is
/// recorded already: this store's random retire id, written when migration
/// 114 was applied. A store rolled back to 113 and upgraded again gets a new
/// id, so the pass runs again; a timestamp could repeat.
fn done_stamp(conn: &Connection) -> rusqlite::Result<Option<String>> {
    let id: String = conn.query_row(
        "SELECT value FROM schema_migrations_meta WHERE key = 'retire_store_id'",
        [],
        |row| row.get(0),
    )?;
    let stamp = format!("retire-store:{id}");
    let done: Option<String> = conn
        .query_row(
            "SELECT value FROM schema_migrations_meta WHERE key = ?1",
            [DONE_KEY],
            |row| row.get(0),
        )
        .optional()?;
    Ok((done.as_deref() != Some(stamp.as_str())).then_some(stamp))
}

/// The tables whose rows show this computer holds a session: those keyed by
/// session id and harness, with an index that finds a session's rows.
fn holding_tables(conn: &Connection) -> rusqlite::Result<Vec<&'static str>> {
    // The tables nearly every held session has rows in come first, so most
    // lookups end at the first.
    const LIKELY: &[&str] = &[
        "compartments",
        "tags",
        "session_meta",
        "message_history_index",
    ];
    let mut candidates: Vec<&'static str> = DELETED
        .iter()
        .filter(|table| matches!(table.scope, Scope::Harness(_)))
        .map(|table| table.name)
        .collect();
    candidates.sort_by_key(|name| {
        LIKELY
            .iter()
            .position(|likely| likely == name)
            .unwrap_or(LIKELY.len())
    });
    let mut tables = Vec::new();
    for name in candidates {
        let indexed: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_index_list(?1) l
                JOIN pragma_index_info(l.name) i WHERE i.seqno = 0 AND i.name = 'session_id' AND l.partial = 0)",
            [name],
            |row| row.get(0),
        )?;
        if indexed {
            tables.push(name);
        }
    }
    Ok(tables)
}

fn holds(
    conn: &Connection,
    tables: &[&str],
    harness: &str,
    session: &str,
) -> rusqlite::Result<bool> {
    for table in tables {
        let found: bool = conn
            .prepare_cached(&format!(
                "SELECT EXISTS(SELECT 1 FROM {} WHERE session_id = ?1 AND harness = ?2)",
                quoted(table)
            ))?
            .query_row([session, harness], |row| row.get(0))?;
        if found {
            return Ok(true);
        }
    }
    Ok(false)
}
