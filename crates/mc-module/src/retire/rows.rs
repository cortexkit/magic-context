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

/// Every agent the table names, with the earliest time a check saw it
/// retired, if one did.
pub(crate) fn agents(conn: &Connection) -> rusqlite::Result<Vec<(String, Option<i64>)>> {
    conn.prepare(
        "SELECT agent_id, MIN(gone_seen_at) FROM session_agent GROUP BY agent_id ORDER BY agent_id",
    )?
    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
    .collect()
}

/// When a check first saw `agent` retired, if one did.
pub(crate) fn gone_seen_at(conn: &Connection, agent: &str) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT MIN(gone_seen_at) FROM session_agent WHERE agent_id = ?1",
        [agent],
        |row| row.get(0),
    )
    .optional()
    .map(Option::flatten)
}

/// Record that a check saw `agent` retired at `now_ms`, keeping an earlier
/// sighting.
pub(crate) fn mark_gone(conn: &Connection, agent: &str, now_ms: i64) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE session_agent SET gone_seen_at = ?2 WHERE agent_id = ?1 AND gone_seen_at IS NULL",
        params![agent, now_ms],
    )
}

/// Forget a sighting of `agent` retired: Entorhinal answered otherwise.
pub(crate) fn clear_gone(conn: &Connection, agent: &str) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE session_agent SET gone_seen_at = NULL WHERE agent_id = ?1 AND gone_seen_at IS NOT NULL",
        [agent],
    )
}

/// `agent` was merged into `into`: its sessions are `into`'s now.
pub(crate) fn repoint(conn: &Connection, agent: &str, into: &str) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE session_agent SET agent_id = ?2, gone_seen_at = NULL WHERE agent_id = ?1",
        params![agent, into],
    )
}

/// The sessions recorded for `agent`.
pub(crate) fn sessions_of(conn: &Connection, agent: &str) -> rusqlite::Result<Vec<SessionRef>> {
    conn.prepare(
        "SELECT runner, harness, session FROM session_agent WHERE agent_id = ?1
          ORDER BY runner, harness, session",
    )?
    .query_map([agent], |row| {
        Ok(SessionRef::new(
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?
    .collect()
}

/// Delete the session's row, the last step of deleting its data, so a
/// deletion cut off before it is found and finished at the next check.
pub(crate) fn remove(
    conn: &Connection,
    session: &SessionRef,
    agent: &str,
) -> rusqlite::Result<usize> {
    conn.execute(
        "DELETE FROM session_agent WHERE runner = ?1 AND harness = ?2 AND session = ?3 AND agent_id = ?4",
        params![session.runner, session.harness, session.session, agent],
    )
}
