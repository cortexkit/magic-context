//! The retire's records: `session_agent` (the agent each chat was started
//! under, as its Setup named it; written once and never changed),
//! `retire_chats` (what a retire decided for a chat id) and `retire_refs`
//! (moved chats Entorhinal lists that hold nothing here).

use std::collections::BTreeSet;

use rusqlite::{params, Connection, OptionalExtension};

use super::tables::{ImportAction, ImportScrub};

impl ImportScrub {
    /// Find what a retire still needs to erase, including any payload on an
    /// existing tombstone. A retry leaves already clean tombstones alone.
    pub(super) fn pending_rows(
        &self,
        conn: &Connection,
        session: &str,
    ) -> rusqlite::Result<Vec<i64>> {
        let mut sql = format!(
            "SELECT rowid FROM {} WHERE destination_session = ?1",
            self.table
        );
        if let Some(finished) = self.tombstone_sql("") {
            sql.push_str(&format!(" AND NOT ({finished})"));
        }
        conn.prepare(&sql)?
            .query_map([session], |row| row.get(0))?
            .collect()
    }

    /// Recheck the destination in the write transaction, not just at discovery.
    pub(super) fn erase_row_sql(&self) -> String {
        let table = self.table;
        let filter = "WHERE rowid = ?1 AND destination_session = ?2";
        match self.action {
            ImportAction::Delete => format!("DELETE FROM {table} {filter}"),
            ImportAction::Tombstone { payload } => {
                let mut sql = format!("UPDATE {table} SET state = 'retired'");
                for column in payload {
                    sql.push_str(&format!(", {column} = NULL"));
                }
                format!("{sql} {filter}")
            }
        }
    }
}

/// The states in which a chat id is closed on this computer: a retire is
/// deleting it, deleted it, or parked its delete. This is the one place the
/// list is written: every query that must leave closed chats out builds its
/// condition with [`closed_sql`] or [`CLOSED_STATES`], and a test fails on any
/// other query that spells the states itself. A parked chat counts as closed
/// because part of its data may still be stored, and none of it may reach a
/// model or a kept memory again.
pub(crate) const CLOSED_STATES: &str = "('deleting', 'deleted', 'parked')";

/// The closed states in which a part of the chat can still be stored: its
/// deletion runs, or failed and waits to be taken up again.
pub(crate) const UNFINISHED_DELETE_STATES: &str = "('deleting', 'parked')";

/// An SQL condition that holds when the chat id in `column` is closed.
pub(crate) fn closed_sql(column: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM retire_chats retire_closed WHERE retire_closed.session = {column} AND retire_closed.state IN {CLOSED_STATES})"
    )
}

use cortexkit_role_compaction::read::SessionRef;

/// A chat's role for its agent. Project removal can erase a delegated chat
/// with a matching worker or reader preset, but a head only goes through retire.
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
/// record already. The module never changes this record: a stamp that names
/// another agent than Entorhinal's list keeps the chat stored. Project
/// removal deletes a matching delegated stamp with its chat. Returns whether
/// a row was added.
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
    // A chat id a retire closed is never recorded: its Setup is refused in
    // the Gate, and the store's closed state covers a write already queued.
    conn.prepare_cached(&format!(
        "INSERT OR IGNORE INTO session_agent (runner, harness, session, agent_id, role, first_seen_at)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6 WHERE NOT {}",
        closed_sql("?3")
    ))?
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

/// The role as stored, so an unrecognized role cannot authorize chat.erase.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Stamp {
    pub runner: String,
    pub harness: String,
    pub agent_id: String,
    pub role: String,
}

impl Stamp {
    pub(crate) fn read_all(conn: &Connection, session: &str) -> rusqlite::Result<Vec<Self>> {
        conn.prepare_cached(
            "SELECT runner, harness, agent_id, role FROM session_agent WHERE session = ?1
             ORDER BY runner, harness",
        )?
        .query_map([session], |row| {
            Ok(Self {
                runner: row.get(0)?,
                harness: row.get(1)?,
                agent_id: row.get(2)?,
                role: row.get(3)?,
            })
        })?
        .collect()
    }

    /// Delete only the delegated stamp that the erase already checked.
    pub(crate) fn delete_delegated(
        &self,
        conn: &Connection,
        session: &str,
    ) -> rusqlite::Result<usize> {
        conn.execute(
            "DELETE FROM session_agent WHERE session = ?1 AND runner = ?2 AND harness = ?3
               AND agent_id = ?4 AND role = ?5",
            params![
                session,
                self.runner,
                self.harness,
                self.agent_id,
                Role::Delegated.as_str()
            ],
        )
    }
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
    conn.prepare(&format!(
        "SELECT session, state FROM retire_chats WHERE state IN {CLOSED_STATES} ORDER BY session"
    ))?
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

/// One key for each Engram session ref to discard after an erase, in the
/// shared metadata table: a project removal or `chat.erase` has no
/// `retire_chats` row to keep them in.
pub(crate) const ERASED_DISCARD_PREFIX: &str = "engram_discard:";

/// A stream of an erased chat. The chat had the name of the stream then, or
/// earlier, before it moved to another harness.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ErasedStream {
    /// The id the chat was erased under.
    pub chat: String,
    pub runner: String,
    pub harness: String,
    pub session: String,
}

/// Record, before chat `session` is erased, the streams to discard once it
/// is gone. Recording one again changes nothing.
pub(crate) fn record_erased_streams(
    conn: &Connection,
    streams: &[ErasedStream],
) -> rusqlite::Result<()> {
    let mut statement = conn.prepare_cached(
        "INSERT INTO schema_migrations_meta (key, value) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
    )?;
    for stream in streams {
        let session_ref = super::engram_ref(&stream.runner, &stream.harness, &stream.session);
        statement.execute(params![
            format!("{ERASED_DISCARD_PREFIX}{session_ref}"),
            serde_json::to_string(stream).expect("a stream is JSON")
        ])?;
    }
    Ok(())
}

/// The streams still to discard of chats that were erased, with their Engram
/// session refs. A chat whose project removal is not through is left out.
pub(crate) fn erased_streams(conn: &Connection) -> rusqlite::Result<Vec<(String, ErasedStream)>> {
    let end = format!("{};", ERASED_DISCARD_PREFIX.trim_end_matches(':'));
    let rows = conn
        .prepare(
            "SELECT meta.key, meta.value FROM schema_migrations_meta AS meta
               LEFT JOIN project_removal_chats AS removing
                 ON removing.session = json_extract(meta.value, '$.chat')
                AND removing.state = 'started'
              WHERE meta.key >= ?1 AND meta.key < ?2 AND removing.session IS NULL
              ORDER BY meta.key",
        )?
        .query_map([ERASED_DISCARD_PREFIX, &end], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .filter_map(|(key, value)| {
            let session_ref = key.strip_prefix(ERASED_DISCARD_PREFIX)?.to_owned();
            Some((session_ref, serde_json::from_str(&value).ok()?))
        })
        .collect())
}

/// Engram discarded the erased chat's stream `session_ref`.
pub(crate) fn erased_stream_discarded(
    conn: &Connection,
    session_ref: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM schema_migrations_meta WHERE key = ?1",
        [format!("{ERASED_DISCARD_PREFIX}{session_ref}")],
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

/// After how many failed attempts to finish a chat's delete it is parked.
pub(crate) const PARK_AFTER: i64 = 3;

/// An attempt to finish the delete of chat id `session` failed with
/// `error`: count it, whatever the error says and whether the module just
/// started or has run for days, so a delete that keeps failing always ends.
/// The error is kept for `ck doctor` and the log only. Returns the count.
pub(crate) fn failed_attempt(
    conn: &Connection,
    session: &str,
    error: &str,
) -> rusqlite::Result<i64> {
    conn.execute(
        "UPDATE retire_chats SET attempts = attempts + 1, last_error = ?2
          WHERE session = ?1 AND state = 'deleting'",
        params![session, error],
    )?;
    conn.query_row(
        "SELECT attempts FROM retire_chats WHERE session = ?1",
        [session],
        |row| row.get(0),
    )
    .optional()
    .map(Option::unwrap_or_default)
}

/// Park the delete of chat id `session`: the retire no longer tries it by
/// itself, its chat id stays closed, and `ck doctor` reports it. Its data may
/// still be stored, so an erase of the chat takes the delete up again
/// ([`unpark`]). In the same transaction the
/// fence comes down when no other chat is being deleted: it exists to keep
/// writes off a chat while its rows go, and a parked chat stays closed
/// through the Gate and [`closed_sql`], so the fence would only slow every other
/// chat's writes until the next start. Returns whether it was parked.
pub(crate) fn park(conn: &mut Connection, session: &str, now_ms: i64) -> rusqlite::Result<bool> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let parked = tx.execute(
        "UPDATE retire_chats SET state = 'parked', state_at = ?2
          WHERE session = ?1 AND state = 'deleting'",
        params![session, now_ms],
    )? == 1;
    if parked {
        crate::context_migrations::retire_114::drop_fence_unless_deleting(&tx)?;
    }
    tx.commit()?;
    Ok(parked)
}

/// Mark the parked delete of chat id `session` as being deleted again, with
/// the fence a running delete needs, in one transaction: a restart part way
/// finishes it as any other delete it finds cut off. The count of failed
/// attempts stays, so one more failure parks it again. Returns the agent it
/// is deleted for, or `None` when no delete of the chat is parked.
pub(crate) fn unpark(
    conn: &mut Connection,
    session: &str,
    now_ms: i64,
) -> rusqlite::Result<Option<String>> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let agent = tx
        .query_row(
            "UPDATE retire_chats SET state = 'deleting', state_at = ?2
              WHERE session = ?1 AND state = 'parked' RETURNING agent_id",
            params![session, now_ms],
            |row| row.get(0),
        )
        .optional()?;
    if agent.is_some() {
        crate::context_migrations::retire_114::create_fence(&tx)?;
    }
    tx.commit()?;
    Ok(agent)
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

/// Whether chat id `session` is closed by a retire or a started project removal.
/// A store from before either fence was added has no holds of that kind.
pub(crate) fn closed_chat(conn: &Connection, session: &str) -> rusqlite::Result<bool> {
    let (retire, removal): (bool, bool) = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'retire_chats'),
                EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'project_removal_chats')",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if !retire && !removal {
        return Ok(false);
    }
    // The setup hold is in memory. Move-in can run in another process, so
    // it must refuse again from the durable decision, including after a crash.
    let removal_sql =
        "EXISTS (SELECT 1 FROM project_removal_chats WHERE session = ?1 AND state = 'started')";
    let check = match (retire, removal) {
        (true, true) => format!("{} OR {removal_sql}", closed_sql("?1")),
        (true, false) => closed_sql("?1"),
        _ => removal_sql.to_owned(),
    };
    conn.prepare_cached(&format!("SELECT {check}"))?
        .query_row([session], |row| row.get(0))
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

/// The key counting every write of a re-keying plan ([`crate::move_batches`]).
pub(crate) const PLAN_EPOCH_KEY: &str = "retire_plan_epoch";

/// Count one write of a re-keying plan, in the plan's own transaction. A
/// retire reads the count before it looks for a chat's holders and again in
/// its decision transaction: if it moved, a plan may have moved rows of the
/// chat in between, unseen by the look, and the chat waits for a later
/// round.
pub(crate) fn bump_plan_epoch(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO schema_migrations_meta (key, value) VALUES (?1, '1')
         ON CONFLICT (key) DO UPDATE SET value = CAST(CAST(value AS INTEGER) + 1 AS TEXT)",
        [PLAN_EPOCH_KEY],
    )?;
    Ok(())
}

/// How many writes re-keying plans have made (see [`bump_plan_epoch`]).
pub(crate) fn plan_epoch(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COALESCE((SELECT CAST(value AS INTEGER) FROM schema_migrations_meta WHERE key = ?1), 0)",
        [PLAN_EPOCH_KEY],
        |row| row.get(0),
    )
}

pub(crate) const PLAN_PREFIX: &str = "retire_plan:";

pub(crate) fn plan_key(session: &str) -> String {
    format!("{PLAN_PREFIX}{session}")
}

pub(crate) const UNFINISHED_PLAN_QUERY: &str =
    "SELECT value FROM schema_migrations_meta WHERE key = ?1";

fn named_plans(conn: &Connection, session: &str) -> rusqlite::Result<Vec<String>> {
    let value: Option<String> = conn
        .query_row(UNFINISHED_PLAN_QUERY, [plan_key(session)], |row| row.get(0))
        .optional()?;
    Ok(value
        .and_then(|value| serde_json::from_str(&value).ok())
        .unwrap_or_default())
}

fn store_plans(conn: &Connection, session: &str, plans: &[String]) -> rusqlite::Result<()> {
    if plans.is_empty() {
        conn.execute(
            "DELETE FROM schema_migrations_meta WHERE key = ?1",
            [plan_key(session)],
        )?;
    } else {
        conn.execute(
            "INSERT INTO schema_migrations_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![
                plan_key(session),
                serde_json::to_string(plans).expect("keys are JSON")
            ],
        )?;
    }
    Ok(())
}

/// Record, in the transaction that stages a re-keying plan, that the plan
/// under `plan` is unfinished for each of `sessions`: one indexed key per
/// chat id, so a retire's decision transaction finds it without reading
/// the plans.
pub(crate) fn name_plan(
    conn: &Connection,
    sessions: &[String],
    plan: &str,
) -> rusqlite::Result<()> {
    for session in sessions {
        let mut plans = named_plans(conn, session)?;
        if !plans.iter().any(|known| known == plan) {
            plans.push(plan.to_owned());
            store_plans(conn, session, &plans)?;
        }
    }
    Ok(())
}

/// The plan under `plan` finished: it no longer names `sessions`.
pub(crate) fn unname_plan(
    conn: &Connection,
    sessions: &[String],
    plan: &str,
) -> rusqlite::Result<()> {
    unname_plan_if_present(conn, sessions, plan).map(|_| ())
}

/// Return whether a hold was released, so a caller can invalidate a retire
/// decision that depended on the index before the removal.
pub(crate) fn unname_plan_if_present(
    conn: &Connection,
    sessions: &[String],
    plan: &str,
) -> rusqlite::Result<bool> {
    let mut changed = false;
    for session in sessions {
        let mut plans = named_plans(conn, session)?;
        let before = plans.len();
        plans.retain(|known| known != plan);
        if plans.len() != before {
            store_plans(conn, session, &plans)?;
            changed = true;
        }
    }
    Ok(changed)
}

/// The unfinished re-keying plans that name chat id `session`, by their
/// progress key. A plan whose mover died stays named until a mover resumes
/// it to its end; `ck doctor` names it with the chats it keeps stored.
pub(crate) fn unfinished_plans(conn: &Connection, session: &str) -> rusqlite::Result<Vec<String>> {
    named_plans(conn, session)
}

/// Index names whose record is absent. A restore can hold a chat before
/// it stages its write plan; only the move journal explains that hold.
pub(crate) fn missing_plan_records(
    conn: &Connection,
) -> rusqlite::Result<BTreeSet<(String, String)>> {
    let upper = format!("{};", PLAN_PREFIX.trim_end_matches(':'));
    conn.prepare(
        "SELECT substr(idx.key, length(?1) + 1), names.value
         FROM schema_migrations_meta idx,
              json_each(CASE WHEN json_valid(idx.value) THEN idx.value ELSE '[]' END) names
         WHERE idx.key >= ?1 AND idx.key < ?2 AND names.type = 'text'
           AND NOT EXISTS (SELECT 1 FROM schema_migrations_meta p WHERE p.key = names.value)",
    )?
    .query_map(params![PLAN_PREFIX, upper], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })?
    .collect()
}
