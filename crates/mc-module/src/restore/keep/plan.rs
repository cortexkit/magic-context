use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use super::{deleted, sessions, Result};

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(super) struct Chat {
    pub harness: String,
    pub session: String,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Plan {
    pub now: i64,
    pub chats: Vec<Chat>,
    pub memories: Vec<i64>,
    pub notes: Vec<i64>,
    pub primers: Vec<i64>,
    context_readable: bool,
    sessions_readable: bool,
}

pub(super) fn read<T: DeserializeOwned>(conn: &Connection, key: &str) -> Result<Option<T>> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM context_store_meta WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value
        .map(|value| serde_json::from_str(&value))
        .transpose()?)
}

pub(super) fn write<T: Serialize>(conn: &Connection, key: &str, value: &T) -> Result<()> {
    conn.execute(
        "INSERT INTO context_store_meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        (key, serde_json::to_string(value)?),
    )?;
    Ok(())
}

pub(super) fn load_or_record(
    db: &Connection,
    store: &Connection,
    old_context: Option<&Connection>,
    old_sessions: Option<&Connection>,
    key: &str,
    now: i64,
    lost: &BTreeSet<String>,
) -> Result<Plan> {
    if let Some(plan) = read::<Plan>(db, key)? {
        if plan.context_readable != old_context.is_some()
            || plan.sessions_readable != old_sessions.is_some()
        {
            return Err(
                "the previous stores are no longer the ones the restore planned to read".into(),
            );
        }
        return Ok(plan);
    }
    let mut before = BTreeSet::new();
    let mut backup = BTreeSet::new();
    let mut omitted = BTreeSet::new();
    let mut closed = deleted::closed_chats(db)?;
    context_chats(db, &mut backup)?;
    sessions::collect(store, &mut backup)?;
    let (memories, notes, primers) = if let Some(old) = old_context {
        closed.extend(deleted::closed_chats(old)?);
        let retired = deleted::retired_agents(old)?;
        let claimed = deleted::claimed_rows(old, "memories")?;
        context_chats(old, &mut before)?;
        if !lost.is_empty() {
            let mut query = old.prepare("SELECT harness, session, agent_id FROM session_agent")?;
            let rows = query.query_map([], |row| Ok((chat_row(row)?, row.get::<_, String>(2)?)))?;
            for row in rows {
                let (chat, agent) = row?;
                if lost.contains(&agent) {
                    omitted.insert(chat);
                }
            }
        }
        let memories = old
            .prepare("SELECT id, level, owner_id FROM memories ORDER BY id")?
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .filter_map(|row| match row {
                Ok((_, level, owner))
                    if level == "agent" && (lost.contains(&owner) || retired.contains(&owner)) =>
                {
                    None
                }
                Ok((id, _, _)) if claimed.contains(&id) => None,
                Ok((id, _, _)) => Some(Ok(id)),
                Err(error) => Some(Err(error)),
            })
            .collect::<rusqlite::Result<_>>()?;
        let ids = |sql, kind| -> rusqlite::Result<Vec<i64>> {
            let claimed = deleted::claimed_rows(old, kind)?;
            old.prepare(sql)?
                .query_map([], |row| row.get(0))?
                .filter(|row| {
                    row.as_ref()
                        .map_or_else(|_| true, |id| !claimed.contains(id))
                })
                .collect()
        };
        (
            memories,
            ids(
                "SELECT id FROM notes WHERE type = 'smart' ORDER BY id",
                "notes",
            )?,
            ids("SELECT id FROM primers ORDER BY id", "primers")?,
        )
    } else {
        Default::default()
    };
    if let Some(old) = old_sessions {
        sessions::collect(old, &mut before)?;
    }
    let plan = Plan {
        now,
        chats: before
            .into_iter()
            .filter(|chat| {
                !backup.contains(chat) && !omitted.contains(chat) && !closed.contains(&chat.session)
            })
            .collect(),
        memories,
        notes,
        primers,
        context_readable: old_context.is_some(),
        sessions_readable: old_sessions.is_some(),
    };
    // Neither store can use copied rows as evidence that the backup held the
    // chat. Commit the complete list before copying even the first memory.
    write(db, key, &plan)?;
    Ok(plan)
}

pub(super) fn chat_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Chat> {
    Ok(Chat {
        harness: row.get(0)?,
        session: row.get(1)?,
    })
}

fn context_chats(db: &Connection, into: &mut BTreeSet<Chat>) -> rusqlite::Result<()> {
    let mut query = db.prepare(
        "SELECT harness, session_id FROM compartments
         UNION SELECT harness, session_id FROM notes WHERE type = 'session' AND session_id IS NOT NULL
         UNION SELECT harness, session_id FROM session_projects
         UNION SELECT harness, session_id FROM session_moved_numbers
         UNION SELECT harness, session FROM session_agent
         UNION SELECT harness, session_id FROM chat_storage_names
         UNION SELECT harness, session_id FROM memory_stage_attempts WHERE stage = 'turn_one' AND state = 'published'
         UNION SELECT destination_harness, destination_session FROM mc_import_records WHERE state = 'done'",
    )?;
    for row in query.query_map([], chat_row)? {
        into.insert(row?);
    }
    Ok(())
}
