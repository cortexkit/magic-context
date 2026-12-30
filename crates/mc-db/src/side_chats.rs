//! Local deletion fences and the release queue. Nothing in these rows contains a prompt.

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[cfg(test)]
#[path = "side_chat_tests.rs"]
mod tests;

pub const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const RECENT_MS: i64 = 8 * DAY_MS;

/// A project removal invalidates both summaries and nightly work; erasing a
/// chat invalidates that chat's summaries and the project's nightly work only.
#[derive(Clone, Copy)]
pub enum Scope<'a> {
    Project(&'a str),
    Chat { harness: &'a str, session: &'a str },
    ProjectNightly(&'a str),
    MemoryOwner { level: &'a str, id: &'a str },
}

impl<'a> Scope<'a> {
    fn key(self) -> (&'static str, &'a str, &'a str) {
        match self {
            Self::Project(id) => ("project", id, ""),
            Self::Chat { harness, session } => ("chat", harness, session),
            Self::ProjectNightly(id) => ("project_nightly", id, ""),
            Self::MemoryOwner { level, id } => ("memory_owner", level, id),
        }
    }
}

pub fn generation(conn: &Connection, scope: Scope<'_>) -> rusqlite::Result<i64> {
    let (kind, owner, name) = scope.key();
    read_generation(conn, kind, owner, name)
}

fn read_generation(
    conn: &Connection,
    kind: &str,
    owner: &str,
    name: &str,
) -> rusqlite::Result<i64> {
    conn.prepare_cached(
        "SELECT generation FROM side_chat_deletion_generations
          WHERE kind = ?1 AND owner = ?2 AND name = ?3",
    )?
    .query_row(params![kind, owner, name], |row| row.get(0))
    .optional()
    .map(|found| found.unwrap_or(0))
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Fence(Vec<(String, String, String, i64)>);

impl Fence {
    pub fn capture(conn: &Connection, scopes: &[Scope<'_>]) -> rusqlite::Result<Self> {
        scopes
            .iter()
            .map(|&scope| {
                let (kind, owner, name) = scope.key();
                Ok((
                    kind.into(),
                    owner.into(),
                    name.into(),
                    generation(conn, scope)?,
                ))
            })
            .collect::<rusqlite::Result<_>>()
            .map(Self)
    }

    pub fn permits(&self, conn: &Connection, independent_memories: bool) -> rusqlite::Result<bool> {
        for (kind, owner, name, generation) in &self.0 {
            if independent_memories && kind == "memory_owner" {
                continue;
            }
            if read_generation(conn, kind, owner, name)? != *generation {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Recover the generations captured before the prompt was assembled, not
    /// the current generations. The analytics fact body stays byte-identical.
    pub fn stored(conn: &Connection, fact_id: &str) -> rusqlite::Result<Option<Self>> {
        let json: Option<String> = conn
            .prepare_cached("SELECT deletion_fence FROM attribution_facts WHERE fact_id = ?1")?
            .query_row([fact_id], |row| row.get::<_, Option<String>>(0))
            .optional()?
            .flatten();
        json.map(|json| {
            serde_json::from_str(&json).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        })
        .transpose()
    }
}

fn advance(tx: &Transaction<'_>, scope: Scope<'_>) -> rusqlite::Result<()> {
    let (kind, owner, name) = scope.key();
    tx.prepare_cached(
        "INSERT INTO side_chat_deletion_generations (kind, owner, name, generation)
         VALUES (?1, ?2, ?3, 1) ON CONFLICT DO UPDATE SET generation = generation + 1",
    )?
    .execute(params![kind, owner, name])?;
    Ok(())
}

/// Advance the scopes and queue their attributed children in the deletion transaction.
pub fn deleted(tx: &Transaction<'_>, scopes: &[Scope<'_>], now: i64) -> rusqlite::Result<()> {
    if scopes.is_empty() {
        return Ok(());
    }
    for &scope in scopes {
        advance(tx, scope)?;
    }
    let mut statement = tx.prepare_cached(
        "SELECT fact_id, body, deletion_fence IS NULL FROM attribution_facts WHERE recorded_at_ms >= ?1",
    )?;
    let facts = statement.query_map([now.saturating_sub(RECENT_MS)], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, bool>(2)?,
        ))
    })?;
    for raw in facts {
        let (fact_id, raw, unstamped) = raw?;
        let Ok(fact) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(child) = attributed_child(&fact) else {
            continue;
        };
        for &scope in scopes {
            if matches_scope(tx, &fact, &child.session, scope)? {
                enqueue(tx, &child, now)?;
                if unstamped {
                    // A send from an older version has no captured fence. A
                    // recovery must still know this deletion invalidated it.
                    let mut stale = Fence::capture(tx, &[scope])?;
                    stale.0[0].3 -= 1;
                    tx.prepare_cached(
                        "UPDATE attribution_facts SET deletion_fence = ?2
                          WHERE fact_id = ?1 AND deletion_fence IS NULL",
                    )?
                    .execute(params![
                        fact_id,
                        serde_json::to_string(&stale).expect("fence serializes")
                    ])?;
                }
                break;
            }
        }
    }
    Ok(())
}

/// The release target always comes from the creation fact's subject, not a
/// supplied parent or one of its routing identifiers. Check the namespace as
/// well so a parent mistakenly recorded as a subject cannot become a target.
fn attributed_child(fact: &Value) -> Option<SessionRef> {
    let subject = &fact["subject"];
    if subject["kind"].as_str() != Some("session") {
        return None;
    }
    let session = subject["session"].as_str()?;
    let own_child = match fact["workload"].as_str()? {
        "dreamer" => fact["parent"].is_null() && session.starts_with("mc-dream:"),
        "summary" => fact["parent"]["session"]
            .as_str()
            .and_then(|parent| session.strip_prefix(parent)?.strip_prefix(':'))
            .is_some_and(|suffix| {
                suffix.starts_with("mc-summary:") || suffix.starts_with("mc-check:")
            }),
        _ => false,
    };
    own_child.then_some(())?;
    Some(SessionRef::new(
        subject["runner"].as_str()?,
        subject["harness"].as_str()?,
        session,
    ))
}

pub fn recorded_as_chat(conn: &Connection, child: &SessionRef) -> rusqlite::Result<bool> {
    conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM session_agent
           WHERE runner = ?1 AND harness = ?2 AND session = ?3)
        OR EXISTS(SELECT 1 FROM session_meta WHERE harness = ?2 AND session_id = ?3 AND is_subagent IS NOT 1)")?
        .query_row(params![child.runner, child.harness, child.session], |row| row.get(0))
}

/// A first summary may already be speaking to a runner without having
/// published the chat's project binding yet.
pub fn attributed_projects(
    conn: &Connection,
    session: &str,
    now: i64,
) -> rusqlite::Result<Vec<String>> {
    let mut statement = conn.prepare_cached(
        "SELECT body FROM attribution_facts
        WHERE recorded_at_ms >= ?1 AND json_valid(body)
          AND json_extract(body, '$.parent.session') = ?2",
    )?;
    let rows = statement.query_map(params![now.saturating_sub(RECENT_MS), session], |row| {
        row.get::<_, String>(0)
    })?;
    let mut projects = Vec::new();
    for row in rows {
        let Ok(body) = serde_json::from_str::<Value>(&row?) else {
            continue;
        };
        if attributed_child(&body).is_some() {
            if let Some(project) = body["project_id"].as_str() {
                projects.push(project.to_owned());
            }
        }
    }
    Ok(projects)
}

fn matches_scope(
    conn: &Connection,
    fact: &Value,
    child: &str,
    scope: Scope<'_>,
) -> rusqlite::Result<bool> {
    let project = fact["project_id"].as_str();
    let nightly = fact["workload"].as_str() == Some("dreamer");
    Ok(match scope {
        Scope::Project(id) => project == Some(id),
        Scope::Chat { harness, session } => {
            child != session
                && fact["parent"]["session"].as_str() == Some(session)
                && fact["parent"]["harness"].as_str() == Some(harness)
        }
        Scope::ProjectNightly(id)
        | Scope::MemoryOwner {
            level: "project",
            id,
        } => nightly && project == Some(id),
        Scope::MemoryOwner { level, id } => {
            nightly && project.is_none() && run_owner_matches(conn, child, level, id)?
        }
    })
}

fn run_owner_matches(
    conn: &Connection,
    child: &str,
    level: &str,
    owner: &str,
) -> rusqlite::Result<bool> {
    // Non-project facts have no project id. Join the run named by the child,
    // including its start time so a restored store's reused id cannot match.
    let Some((run, _)) = child
        .strip_prefix("mc-dream:")
        .and_then(|name| name.split_once('.'))
    else {
        return Ok(false);
    };
    let Some((id, started_at)) = run.split_once('-').and_then(|(id, start)| {
        Some((
            id.parse::<i64>().ok()?,
            i64::from_str_radix(start, 16).ok()?,
        ))
    }) else {
        return Ok(false);
    };
    conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM dream_task_runs
          WHERE id = ?1 AND started_at = ?2 AND level = ?3 AND owner_id = ?4)",
    )?
    .query_row(params![id, started_at, level, owner], |row| row.get(0))
}

fn enqueue(conn: &Connection, chat: &SessionRef, now: i64) -> rusqlite::Result<()> {
    if recorded_as_chat(conn, chat)? {
        return Ok(());
    }
    conn.prepare_cached(
        "INSERT INTO side_chat_releases (runner, harness, session, enqueued_at_ms, next_attempt_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?4) ON CONFLICT DO NOTHING",
    )?
    .execute(params![chat.runner, chat.harness, chat.session, now])?;
    Ok(())
}

/// A just-completed send might have created a child after the worker received
/// `absent`. Only requeue a child proved by the same creation fact as a delete.
pub fn requeue(conn: &Connection, chat: &SessionRef, now: i64) -> rusqlite::Result<()> {
    let mut statement = conn.prepare_cached(
        "SELECT body FROM attribution_facts WHERE recorded_at_ms >= ?1 AND json_valid(body) AND
         json_extract(body, '$.subject.runner') = ?2 AND
         json_extract(body, '$.subject.harness') = ?3 AND
         json_extract(body, '$.subject.session') = ?4",
    )?;
    let mut rows = statement.query(params![
        now.saturating_sub(RECENT_MS),
        chat.runner,
        chat.harness,
        chat.session
    ])?;
    let mut attributed = false;
    while let Some(row) = rows.next()? {
        let body: String = row.get(0)?;
        if serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|fact| attributed_child(&fact))
            .is_some()
        {
            attributed = true;
            break;
        }
    }
    if !attributed || recorded_as_chat(conn, chat)? {
        return Ok(());
    }
    conn.prepare_cached(
        "INSERT INTO side_chat_releases (runner, harness, session, enqueued_at_ms, next_attempt_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?4) ON CONFLICT DO UPDATE SET
         revision = revision + 1, next_attempt_at_ms = min(next_attempt_at_ms, excluded.next_attempt_at_ms)",
    )?
    .execute(params![chat.runner, chat.harness, chat.session, now])?;
    Ok(())
}

/// A keeper review records verdicts under its review key, not the runner's
/// child ID. Check all attributed attempts that could have supplied evidence.
pub fn keeper_input_deleted(conn: &Connection, name: &str, now: i64) -> rusqlite::Result<bool> {
    requeue_invalidated_nightly(conn, &format!("mc-dream:{name}:"), now)
}

pub fn nightly_input_deleted(conn: &Connection, run: &str, now: i64) -> rusqlite::Result<bool> {
    let task = requeue_invalidated_nightly(conn, &format!("mc-dream:{run}."), now)?;
    let keeper = requeue_invalidated_nightly(conn, &format!("mc-dream:keeper-{run}-"), now)?;
    Ok(task || keeper)
}

fn requeue_invalidated_nightly(
    conn: &Connection,
    prefix: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    let mut statement = conn.prepare_cached(
        "SELECT body, deletion_fence FROM attribution_facts
        WHERE recorded_at_ms >= ?1 AND deletion_fence IS NOT NULL AND json_valid(body)
          AND substr(json_extract(body, '$.subject.session'), 1, length(?2)) = ?2",
    )?;
    let rows = statement.query_map(params![now.saturating_sub(RECENT_MS), prefix], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut deleted = false;
    for row in rows {
        let (body, json) = row?;
        let Ok(body) = serde_json::from_str::<Value>(&body) else {
            continue;
        };
        let Some(child) = attributed_child(&body) else {
            continue;
        };
        let fence: Fence = serde_json::from_str(&json).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                1,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
        if !fence.permits(conn, false)? {
            requeue(conn, &child, now)?;
            deleted = true;
        }
    }
    Ok(deleted)
}

pub struct Release {
    pub chat: SessionRef,
    pub enqueued_at_ms: i64,
    pub attempts: u32,
    revision: i64,
}

pub fn due(conn: &Connection, now: i64, limit: u32) -> rusqlite::Result<Vec<Release>> {
    conn.prepare_cached(
        "SELECT runner, harness, session, enqueued_at_ms, attempts, revision
           FROM side_chat_releases WHERE next_attempt_at_ms <= ?1
          ORDER BY next_attempt_at_ms LIMIT ?2",
    )?
    .query_map(params![now, limit], |row| {
        Ok(Release {
            chat: SessionRef::new(
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ),
            enqueued_at_ms: row.get(3)?,
            attempts: row.get(4)?,
            revision: row.get(5)?,
        })
    })?
    .collect()
}

pub fn settled(conn: &Connection, release: &Release) -> rusqlite::Result<bool> {
    conn.prepare_cached(
        "DELETE FROM side_chat_releases
          WHERE runner = ?1 AND harness = ?2 AND session = ?3 AND revision = ?4",
    )?
    .execute(params![
        release.chat.runner,
        release.chat.harness,
        release.chat.session,
        release.revision
    ])
    .map(|changed| changed != 0)
}

pub fn retry_at(conn: &Connection, release: &Release, next: i64) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "UPDATE side_chat_releases SET next_attempt_at_ms = ?5, attempts = attempts + 1
          WHERE runner = ?1 AND harness = ?2 AND session = ?3 AND revision = ?4",
    )?
    .execute(params![
        release.chat.runner,
        release.chat.harness,
        release.chat.session,
        release.revision,
        next
    ])?;
    Ok(())
}
