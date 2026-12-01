//! The `session_agent` table: which agent each session belongs to.

use rusqlite::{params, Connection, OptionalExtension};

use cortexkit_role_compaction::read::SessionRef;

/// A session's role for its agent. It is a record only: every session of a
/// retired agent is deleted whatever its role, and no code decides
/// anything by it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    /// The agent's own session.
    Head,
    /// A worker, reader or consult the agent started.
    Delegated,
}

impl Role {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Role::Head => "head",
            Role::Delegated => "delegated",
        }
    }
}

/// One row to record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Row {
    pub session: SessionRef,
    pub agent_id: String,
    pub role: Role,
}

/// Record `row` unless the session has one already; an existing row is never
/// changed. Returns whether a row was added.
pub(crate) fn insert(conn: &Connection, row: &Row, now_ms: i64) -> rusqlite::Result<bool> {
    // An empty or blank agent id names no agent, and an empty runner,
    // harness or chat id names no chat: never record them. An empty runner
    // is written only by [`insert_context_only`].
    if !super::usable_agent(&row.agent_id)
        || [
            &row.session.runner,
            &row.session.harness,
            &row.session.session,
        ]
        .iter()
        .any(|part| part.trim().is_empty())
    {
        return Ok(false);
    }
    // A chat recorded from `context.db` alone, under no runner: once it was
    // deleted, it is never recorded for that agent again under any runner;
    // while it is still recorded, this Setup (the runner's request that sets
    // the chat up here) names its runner, and the one
    // row is re-keyed to it.
    let context_only: Option<String> = conn
        .prepare_cached(
            "SELECT state FROM session_agent
              WHERE runner = '' AND harness = ?1 AND session = ?2 AND agent_id = ?3",
        )?
        .query_row(
            params![row.session.harness, row.session.session, row.agent_id],
            |found| found.get(0),
        )
        .optional()?;
    match context_only.as_deref() {
        Some("deleted") => return Ok(false),
        Some("recorded") => {
            let moved = conn
                .prepare_cached(
                    "UPDATE session_agent SET runner = ?1
                      WHERE runner = '' AND harness = ?2 AND session = ?3 AND state = 'recorded'
                        AND NOT EXISTS (SELECT 1 FROM session_agent
                                         WHERE runner = ?1 AND harness = ?2 AND session = ?3)",
                )?
                .execute(params![
                    row.session.runner,
                    row.session.harness,
                    row.session.session
                ])?;
            if moved == 1 {
                return Ok(true);
            }
        }
        _ => {}
    }
    // A row a move brought is confirmed by the chat's first Setup here: the
    // scope stamp is the authority, and corrects the agent if it differs.
    let moved: Option<String> = conn
        .prepare_cached(
            "SELECT agent_id FROM session_agent
              WHERE runner = ?1 AND harness = ?2 AND session = ?3 AND state = 'recorded'
                AND confirmed = 0",
        )?
        .query_row(
            params![row.session.runner, row.session.harness, row.session.session],
            |found| found.get(0),
        )
        .optional()?;
    if let Some(moved) = moved {
        if moved != row.agent_id {
            tracing::warn!(
                runner = %row.session.runner,
                harness = %row.session.harness,
                session = %row.session.session,
                moved = %moved,
                stamped = %row.agent_id,
                "ck-mc: retire: a moved chat's first Setup names another agent than the move did; the Setup's agent is recorded"
            );
        }
        conn.prepare_cached(
            "UPDATE session_agent SET agent_id = ?4, role = ?5, confirmed = 1
              WHERE runner = ?1 AND harness = ?2 AND session = ?3 AND state = 'recorded'",
        )?
        .execute(params![
            row.session.runner,
            row.session.harness,
            row.session.session,
            row.agent_id,
            row.role.as_str()
        ])?;
        return Ok(moved != row.agent_id);
    }
    conn.prepare_cached(
        "INSERT OR IGNORE INTO session_agent (runner, harness, session, agent_id, role, first_seen_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?
    .execute(params![
        row.session.runner,
        row.session.harness,
        row.session.session,
        row.agent_id,
        row.role.as_str(),
        now_ms
    ])
    .map(|added| added == 1)
}

/// Record a chat that exists only in `context.db`, which keys a chat by
/// harness and id and knows no runner: under an empty runner, only when no
/// row of any runner records that harness and id already. Only the
/// one-time attribution pass calls this, after checking that `sessions.db`
/// holds no chat with that harness and id.
pub(crate) fn insert_context_only(
    conn: &Connection,
    harness: &str,
    session: &str,
    agent: &str,
    role: Role,
    now_ms: i64,
) -> rusqlite::Result<bool> {
    if !super::usable_agent(agent) || harness.trim().is_empty() || session.trim().is_empty() {
        return Ok(false);
    }
    conn.prepare_cached(
        "INSERT INTO session_agent (runner, harness, session, agent_id, role, first_seen_at)
         SELECT '', ?1, ?2, ?3, ?4, ?5
          WHERE NOT EXISTS (SELECT 1 FROM session_agent WHERE harness = ?1 AND session = ?2)",
    )?
    .execute(params![harness, session, agent, role.as_str(), now_ms])
    .map(|added| added == 1)
}

/// Re-key a chat recorded under no runner to `runner`, the one runner that
/// now holds it; false when another row records that runner already.
pub(crate) fn rekey_context_only(
    conn: &Connection,
    harness: &str,
    session: &str,
    runner: &str,
) -> rusqlite::Result<bool> {
    conn.execute(
        "UPDATE session_agent SET runner = ?1
          WHERE runner = '' AND harness = ?2 AND session = ?3 AND state = 'recorded'
            AND NOT EXISTS (SELECT 1 FROM session_agent
                             WHERE runner = ?1 AND harness = ?2 AND session = ?3)",
        params![runner, harness, session],
    )
    .map(|moved| moved == 1)
}

/// Forget a chat recorded under no runner whose harness and id real runners
/// now hold: their own rows decide what happens to it.
pub(crate) fn forget_context_only(
    conn: &Connection,
    harness: &str,
    session: &str,
) -> rusqlite::Result<usize> {
    conn.execute(
        "DELETE FROM session_agent WHERE runner = '' AND harness = ?1 AND session = ?2 AND state = 'recorded'",
        params![harness, session],
    )
}

/// Every agent with a chat still recorded for it, with the earliest time a
/// check saw it retired, if one did (for display; see [`super::Retire`]).
pub(crate) fn agents(conn: &Connection) -> rusqlite::Result<Vec<(String, Option<i64>)>> {
    conn.prepare(
        "SELECT agent_id, MIN(gone_seen_at) FROM session_agent WHERE state = 'recorded'
          GROUP BY agent_id ORDER BY agent_id",
    )?
    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
    .collect()
}

/// Record, for people to read, that a check saw `agent` retired at
/// `now_ms`, keeping an earlier sighting.
pub(crate) fn mark_gone(conn: &Connection, agent: &str, now_ms: i64) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE session_agent SET gone_seen_at = ?2
          WHERE agent_id = ?1 AND state = 'recorded' AND gone_seen_at IS NULL",
        params![agent, now_ms],
    )
}

/// Forget a sighting of `agent` retired: Entorhinal answered otherwise.
pub(crate) fn clear_gone(conn: &Connection, agent: &str) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE session_agent SET gone_seen_at = NULL
          WHERE agent_id = ?1 AND state = 'recorded' AND gone_seen_at IS NOT NULL",
        [agent],
    )
}

/// `agent` was merged into `into`: its recorded chats are `into`'s now. A
/// chat being deleted or deleted keeps the agent it was deleted for.
pub(crate) fn repoint(conn: &Connection, agent: &str, into: &str) -> rusqlite::Result<usize> {
    if !super::usable_agent(into) {
        return Ok(0);
    }
    conn.execute(
        "UPDATE session_agent SET agent_id = ?2, gone_seen_at = NULL
          WHERE agent_id = ?1 AND state = 'recorded'",
        params![agent, into],
    )
}

fn session_ref(row: &rusqlite::Row) -> rusqlite::Result<SessionRef> {
    Ok(SessionRef::new(
        row.get::<_, String>(0)?,
        row.get::<_, String>(1)?,
        row.get::<_, String>(2)?,
    ))
}

/// The chats of `agent` that are recorded or being deleted.
pub(crate) fn sessions_of(conn: &Connection, agent: &str) -> rusqlite::Result<Vec<SessionRef>> {
    conn.prepare(
        "SELECT runner, harness, session FROM session_agent
          WHERE agent_id = ?1 AND state <> 'deleted' ORDER BY runner, harness, session",
    )?
    .query_map([agent], session_ref)?
    .collect()
}

/// Every chat being deleted, with its agent and reach: a delete cut off by
/// a restart, which the next check finishes.
pub(crate) fn deleting(conn: &Connection) -> rusqlite::Result<Vec<(SessionRef, String, i64)>> {
    conn.prepare(
        "SELECT runner, harness, session, agent_id, reach FROM session_agent
          WHERE state = 'deleting' ORDER BY runner, harness, session",
    )?
    .query_map([], |row| Ok((session_ref(row)?, row.get(3)?, row.get(4)?)))?
    .collect()
}

/// The other chats with the same id as `session`, under any runner or
/// harness, that are not deleted: `(runner, harness)`.
pub(crate) fn sharing(
    conn: &Connection,
    session: &SessionRef,
) -> rusqlite::Result<Vec<(String, String)>> {
    conn.prepare(
        "SELECT runner, harness FROM session_agent
          WHERE session = ?3 AND state <> 'deleted' AND NOT (runner = ?1 AND harness = ?2)",
    )?
    .query_map(
        params![session.runner, session.harness, session.session],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?
    .collect()
}

/// Mark the chat as being deleted, reaching `reach`. Its own commit: from
/// here on the fence drops writes for it and nothing serves it. Returns
/// false when the chat is not recorded or being deleted for `agent`.
pub(crate) fn begin_delete(
    conn: &Connection,
    session: &SessionRef,
    agent: &str,
    reach: i64,
    now_ms: i64,
) -> rusqlite::Result<bool> {
    // The fence is created in the same transaction as the state it serves,
    // so a chat is never `deleting` without it, even across a crash.
    conn.execute_batch("SAVEPOINT retire_begin_delete")?;
    let begun = (|| {
        let changed = conn.execute(
            "UPDATE session_agent SET state = 'deleting', reach = ?5, state_at = ?6
              WHERE runner = ?1 AND harness = ?2 AND session = ?3 AND agent_id = ?4
                AND state IN ('recorded', 'deleting')",
            params![
                session.runner,
                session.harness,
                session.session,
                agent,
                reach,
                now_ms
            ],
        )?;
        if changed == 1 {
            crate::context_migrations::retire_114::create_fence(conn)?;
        }
        Ok(changed == 1)
    })();
    match begun {
        Ok(begun) => {
            conn.execute_batch("RELEASE retire_begin_delete")?;
            Ok(begun)
        }
        Err(error) => {
            conn.execute_batch("ROLLBACK TO retire_begin_delete; RELEASE retire_begin_delete")?;
            Err(error)
        }
    }
}

/// Mark the chat deleted, the last step of deleting its data, and return
/// how many writes the fence dropped while it was being deleted. The row
/// stays, ids only, so the chat is never recorded for an agent again.
pub(crate) fn finish_delete(
    conn: &Connection,
    session: &SessionRef,
    agent: &str,
    now_ms: i64,
) -> rusqlite::Result<i64> {
    let fenced: i64 = conn
        .query_row(
            "SELECT fenced_writes FROM session_agent
              WHERE runner = ?1 AND harness = ?2 AND session = ?3 AND agent_id = ?4",
            params![session.runner, session.harness, session.session, agent],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0);
    conn.execute(
        "UPDATE session_agent SET state = 'deleted', state_at = ?5, gone_seen_at = NULL
          WHERE runner = ?1 AND harness = ?2 AND session = ?3 AND agent_id = ?4
            AND state = 'deleting'",
        params![
            session.runner,
            session.harness,
            session.session,
            agent,
            now_ms
        ],
    )?;
    Ok(fenced)
}

/// The state of the chat's row, if it has one.
pub(crate) fn state(conn: &Connection, session: &SessionRef) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT state FROM session_agent WHERE runner = ?1 AND harness = ?2 AND session = ?3",
        params![session.runner, session.harness, session.session],
        |row| row.get(0),
    )
    .optional()
}
