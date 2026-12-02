//! The retire's records: `session_agent` (the agent each chat was started
//! under, as its Setup named it; written once and never changed),
//! `retire_chats` (what a retire decided for a chat id) and `retire_refs`
//! (moved chats Entorhinal lists that hold nothing here).

use rusqlite::{params, Connection, OptionalExtension};

use cortexkit_role_compaction::read::SessionRef;

/// A chat's role for its agent. A record only: no code decides anything by
/// it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    /// The agent's own chat.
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

/// One stamp to record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Row {
    pub session: SessionRef,
    pub agent_id: String,
    pub role: Role,
}

/// Record `row`, the agent a chat's Setup names, unless the chat has a
/// record already. A record is written once and never changed or deleted:
/// it is the module's own fact of who started the chat, and one that names
/// another agent than Entorhinal's list keeps the chat stored. Returns
/// whether a row was added.
pub(crate) fn insert(conn: &Connection, row: &Row, now_ms: i64) -> rusqlite::Result<bool> {
    // An empty or blank agent id names no agent, and an empty runner,
    // harness or chat id names no chat: never record them.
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

/// Every stamp of chat id `session`: `(runner, harness, agent_id)`.
pub(crate) fn stamps(
    conn: &Connection,
    session: &str,
) -> rusqlite::Result<Vec<(String, String, String)>> {
    conn.prepare_cached(
        "SELECT runner, harness, agent_id FROM session_agent WHERE session = ?1
          ORDER BY runner, harness",
    )?
    .query_map([session], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
    .collect()
}

/// What a retire decided for chat id `session`: its state and agent.
pub(crate) fn decided(
    conn: &Connection,
    session: &str,
) -> rusqlite::Result<Option<(String, String)>> {
    conn.query_row(
        "SELECT state, agent_id FROM retire_chats WHERE session = ?1",
        [session],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
}

/// Every chat id being deleted, with its agent: a delete cut off by a
/// restart or an error, which the next check finishes.
pub(crate) fn deleting(conn: &Connection) -> rusqlite::Result<Vec<(String, String)>> {
    conn.prepare(
        "SELECT session, agent_id FROM retire_chats WHERE state = 'deleting' ORDER BY session",
    )?
    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
    .collect()
}

/// Every chat id closed on this computer: being deleted, deleted, or with
/// its delete parked, with its state. Read at start, before anything is
/// served.
pub(crate) fn closed(conn: &Connection) -> rusqlite::Result<Vec<(String, String)>> {
    conn.prepare(
        "SELECT session, state FROM retire_chats WHERE state IN ('deleting', 'deleted', 'parked')
          ORDER BY session",
    )?
    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
    .collect()
}

/// Mark chat id `session` `deleting` for `agent` and raise the fence, in one
/// savepoint, so a chat is never `deleting` without it, even across a crash.
/// A chat left stored before is decided again; one being deleted, deleted
/// or parked is left as it is. Returns whether it is now `deleting`.
pub(crate) fn begin_delete(
    conn: &Connection,
    session: &str,
    agent: &str,
    now_ms: i64,
) -> rusqlite::Result<bool> {
    conn.execute_batch("SAVEPOINT retire_begin_delete")?;
    let begun = (|| {
        conn.execute(
            "INSERT INTO retire_chats (session, agent_id, state, state_at)
             VALUES (?1, ?2, 'deleting', ?3)
             ON CONFLICT (session) DO UPDATE
                SET agent_id = excluded.agent_id, state = 'deleting', reason = NULL,
                    state_at = excluded.state_at
              WHERE retire_chats.state = 'left_stored'",
            params![session, agent, now_ms],
        )?;
        let state: Option<String> = conn
            .query_row(
                "SELECT state FROM retire_chats WHERE session = ?1 AND agent_id = ?2",
                params![session, agent],
                |row| row.get(0),
            )
            .optional()?;
        let deleting = state.as_deref() == Some("deleting");
        if deleting {
            crate::context_migrations::retire_114::create_fence(conn)?;
        }
        Ok(deleting)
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

/// Record, with the decision to delete chat id `session`, the Engram session
/// refs to discard once it is deleted.
pub(crate) fn record_discards(
    conn: &Connection,
    session: &str,
    refs: &[String],
) -> rusqlite::Result<()> {
    if refs.is_empty() {
        return Ok(());
    }
    conn.execute(
        "UPDATE retire_chats SET discards = ?2 WHERE session = ?1 AND state = 'deleting'",
        params![session, serde_json::to_string(refs).expect("refs are JSON")],
    )?;
    Ok(())
}

/// Every deleted chat id with the Engram session refs still to discard.
pub(crate) fn pending_discards(conn: &Connection) -> rusqlite::Result<Vec<(String, Vec<String>)>> {
    conn.prepare(
        "SELECT session, discards FROM retire_chats
          WHERE state = 'deleted' AND discards IS NOT NULL ORDER BY session",
    )?
    .query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?
    .map(|row| {
        row.map(|(session, refs)| (session, serde_json::from_str(&refs).unwrap_or_default()))
    })
    .collect()
}

/// Engram discarded `session_ref` of chat id `session`: it is no longer
/// pending.
pub(crate) fn discarded(
    conn: &Connection,
    session: &str,
    session_ref: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE retire_chats SET discards = (
             SELECT CASE WHEN count(*) = 0 THEN NULL ELSE json_group_array(value) END
               FROM json_each(retire_chats.discards) WHERE value <> ?2)
          WHERE session = ?1 AND discards IS NOT NULL",
        params![session, session_ref],
    )?;
    Ok(())
}

/// Record that chat id `session` of retired agent `agent` is left stored,
/// for `reason`, with nothing else changed. A chat being deleted, deleted
/// or parked keeps its record; one left stored before takes the new reason.
/// Writes only when the record changes. Returns whether it did.
pub(crate) fn leave_stored(
    conn: &Connection,
    session: &str,
    agent: &str,
    reason: &str,
    now_ms: i64,
) -> rusqlite::Result<bool> {
    let current: Option<(String, Option<String>, String)> = conn
        .query_row(
            "SELECT state, reason, agent_id FROM retire_chats WHERE session = ?1",
            [session],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    match current {
        Some((state, _, _)) if state != "left_stored" => return Ok(false),
        Some((_, Some(was), named)) if was == reason && named == agent => return Ok(false),
        _ => {}
    }
    conn.execute(
        "INSERT INTO retire_chats (session, agent_id, state, reason, state_at)
         VALUES (?1, ?2, 'left_stored', ?3, ?4)
         ON CONFLICT (session) DO UPDATE
            SET agent_id = excluded.agent_id, reason = excluded.reason,
                state_at = excluded.state_at
          WHERE retire_chats.state = 'left_stored'",
        params![session, agent, reason, now_ms],
    )
    .map(|changed| changed == 1)
}

/// Every chat id recorded as left stored, with its reason.
pub(crate) fn left_stored(conn: &Connection) -> rusqlite::Result<Vec<(String, String)>> {
    conn.prepare(
        "SELECT session, reason FROM retire_chats WHERE state = 'left_stored' ORDER BY session",
    )?
    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
    .collect()
}

/// Forget that chat id `session` was left stored: Entorhinal's list no
/// longer names it, or a read found every condition of its delete to hold.
pub(crate) fn forget_left_stored(conn: &Connection, session: &str) -> rusqlite::Result<usize> {
    conn.execute(
        "DELETE FROM retire_chats WHERE session = ?1 AND state = 'left_stored'",
        [session],
    )
}

/// What a read found for a moved chat that was never opened here, by the
/// ref of its move.
pub(crate) type FoundRefs = std::collections::BTreeMap<(String, String), &'static str>;

/// Make `retire_refs` hold exactly `found`, stamped `now_ms` where a ref is
/// new or its finding changed. Writes only when something changes.
pub(crate) fn replace_refs(
    conn: &Connection,
    found: &FoundRefs,
    now_ms: i64,
) -> rusqlite::Result<()> {
    let stored: FoundRefs = conn
        .prepare("SELECT ref_kind, ref, found FROM retire_refs")?
        .query_map([], |row| {
            Ok((
                (row.get::<_, String>(0)?, row.get::<_, String>(1)?),
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .map(|(key, value)| {
            let known = if value == super::round::JOURNAL_UNREADABLE {
                super::round::JOURNAL_UNREADABLE
            } else {
                super::round::NOTHING_STORED_HERE
            };
            (key, known)
        })
        .collect();
    if stored == *found {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    for key in stored.keys() {
        if !found.contains_key(key) {
            tx.execute(
                "DELETE FROM retire_refs WHERE ref_kind = ?1 AND ref = ?2",
                params![key.0, key.1],
            )?;
        }
    }
    for (key, value) in found {
        if stored.get(key) != Some(value) {
            tx.execute(
                "INSERT INTO retire_refs (ref_kind, ref, found, seen_at) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (ref_kind, ref) DO UPDATE SET found = excluded.found, seen_at = excluded.seen_at",
                params![key.0, key.1, value, now_ms],
            )?;
        }
    }
    tx.commit()
}

/// After how many module starts in a row that failed to finish a chat's
/// delete with the same error the delete is parked.
pub(crate) const PARK_AFTER: i64 = 3;

/// Finishing the delete of chat id `session` failed with `error` at a
/// module start: count the start, starting over at one when the error
/// differs from the last. Returns the count.
pub(crate) fn failed_at_start(
    conn: &Connection,
    session: &str,
    error: &str,
) -> rusqlite::Result<i64> {
    conn.execute(
        "UPDATE retire_chats
            SET failed_starts = CASE WHEN last_error IS ?2 THEN failed_starts + 1 ELSE 1 END,
                last_error = ?2
          WHERE session = ?1 AND state = 'deleting'",
        params![session, error],
    )?;
    conn.query_row(
        "SELECT failed_starts FROM retire_chats WHERE session = ?1",
        [session],
        |row| row.get(0),
    )
    .optional()
    .map(Option::unwrap_or_default)
}

/// Park the delete of chat id `session`: it is no longer tried, its chat id
/// stays closed, and `ck doctor` reports it. Returns whether it was parked.
pub(crate) fn park(conn: &Connection, session: &str, now_ms: i64) -> rusqlite::Result<bool> {
    conn.execute(
        "UPDATE retire_chats SET state = 'parked', state_at = ?2
          WHERE session = ?1 AND state = 'deleting'",
        params![session, now_ms],
    )
    .map(|changed| changed == 1)
}

/// Mark chat id `session` deleted, the last step of deleting its data, and
/// return how many late writes to the chat the store's triggers dropped
/// while it was being deleted (`fenced_writes`, see
/// [`crate::context_migrations::retire_114`]) and
/// how many clause evidence rows of the memories its quotes were removed
/// from the delete found and left. The row stays, ids only, and closes the
/// chat id on this computer.
pub(crate) fn finish_delete(
    conn: &Connection,
    session: &str,
    now_ms: i64,
) -> rusqlite::Result<(i64, i64)> {
    let counts: (i64, i64) = conn
        .query_row(
            "SELECT fenced_writes, clause_evidence_rows FROM retire_chats WHERE session = ?1",
            [session],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .unwrap_or((0, 0));
    conn.execute(
        "UPDATE retire_chats SET state = 'deleted', state_at = ?2
          WHERE session = ?1 AND state = 'deleting'",
        params![session, now_ms],
    )?;
    Ok(counts)
}

/// Whether chat id `session` is closed on this computer: a retire is
/// deleting it, deleted it, or parked its delete. A store without the table closes nothing.
pub(crate) fn closed_chat(conn: &Connection, session: &str) -> rusqlite::Result<bool> {
    let present: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'retire_chats')",
        [],
        |row| row.get(0),
    )?;
    if !present {
        return Ok(false);
    }
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM retire_chats WHERE session = ?1
            AND state IN ('deleting', 'deleted', 'parked'))",
        [session],
        |row| row.get(0),
    )
}

/// The `schema_migrations_meta` key that records the last unknown read of
/// Entorhinal's list caused by a member this build does not know. Local
/// state of this computer's store: nothing shares, moves or deletes it with
/// a chat, and the rollback to 113 removes it with the retire's other keys
/// (`retire_%`).
pub(crate) const UNKNOWN_MEMBER_KEY: &str = "retire_list_unknown_member";

/// Record that a read of the list was unknown because of the member at
/// `path` (its place only, never its value), with when it was first seen.
/// The record is written only when the path differs from the one recorded;
/// returns whether it was written.
pub(crate) fn note_unknown_member(
    conn: &Connection,
    path: &str,
    now_ms: i64,
) -> rusqlite::Result<bool> {
    if unknown_member(conn)?.is_some_and(|(recorded, _)| recorded == path) {
        return Ok(false);
    }
    let value = serde_json::json!({"path": path, "since_ms": now_ms}).to_string();
    conn.execute(
        "INSERT INTO schema_migrations_meta (key, value) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![UNKNOWN_MEMBER_KEY, value],
    )?;
    Ok(true)
}

/// The recorded member path and when it was first seen, if any.
pub(crate) fn unknown_member(conn: &Connection) -> rusqlite::Result<Option<(String, i64)>> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM schema_migrations_meta WHERE key = ?1",
            [UNKNOWN_MEMBER_KEY],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.and_then(|value| {
        let value: serde_json::Value = serde_json::from_str(&value).ok()?;
        Some((
            value.get("path")?.as_str()?.to_owned(),
            value.get("since_ms")?.as_i64()?,
        ))
    }))
}

/// A complete read: forget the recorded member. Writes nothing when none is
/// recorded, so a round with nobody retired stays read-only.
pub(crate) fn forget_unknown_member(conn: &Connection) -> rusqlite::Result<()> {
    let recorded: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM schema_migrations_meta WHERE key = ?1)",
        [UNKNOWN_MEMBER_KEY],
        |row| row.get(0),
    )?;
    if recorded {
        conn.execute(
            "DELETE FROM schema_migrations_meta WHERE key = ?1",
            [UNKNOWN_MEMBER_KEY],
        )?;
    }
    Ok(())
}
