//! Chat import records are keyed by source. Replies are keyed by request.

use cortexkit_role_compaction::{read::SessionRef, wire::Refusal};
use rusqlite::{params, Connection, OptionalExtension, Row, TransactionBehavior};
use serde_json::json;

use super::service::{ReplyKey, StoredReply};
use super::wire::{Destination, RunParams, Source};
use crate::store::{Durable, MoveReplyReceipt, Store};

#[derive(Debug)]
pub(super) struct Record {
    pub source: Source,
    pub target: Destination,
    pub runner_known: bool,
    pub state: String,
    pub import_id: String,
    agent_id: String,
}

impl Record {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        let runner: Option<String> = row.get(4)?;
        Ok(Self {
            source: Source {
                harness: row.get(0)?,
                session: row.get(1)?,
            },
            runner_known: runner.is_some(),
            target: Destination {
                harness: row.get(2)?,
                session: row.get(3)?,
                runner: runner.unwrap_or_default(),
                session_ref: row.get::<_, Option<String>>(7)?.unwrap_or_default(),
            },
            state: row.get(5)?,
            import_id: row.get::<_, Option<String>>(6)?.unwrap_or_default(),
            agent_id: row.get::<_, Option<String>>(8)?.unwrap_or_default(),
        })
    }

    pub fn already_imported(&self) -> Refusal {
        Refusal::new(
            "already_imported",
            "The source chat has already been imported.",
            Some(json!({
                "import_id": self.import_id, "agent_id": self.agent_id, "session_ref": self.target.session_ref,
            })),
        )
    }
}

const RECORD: &str = "SELECT source_harness, source_session, destination_harness,
    destination_session, destination_runner, state, import_id, session_ref, agent_id
    FROM mc_import_records";

pub(super) fn find(conn: &Connection, source: &Source) -> rusqlite::Result<Option<Record>> {
    conn.query_row(
        &format!("{RECORD} WHERE source_harness=?1 AND source_session=?2"),
        params![source.harness, source.session],
        Record::from_row,
    )
    .optional()
}

pub(super) fn unfinished(conn: &Connection) -> rusqlite::Result<Vec<Record>> {
    conn.prepare(&format!(
        "{RECORD} WHERE state IN ('in_progress','finishing')"
    ))?
    .query_map([], Record::from_row)?
    .collect()
}

const ACTIVE_IMPORT: &str =
    "SELECT 1 FROM mc_import_records WHERE state IN ('finishing','in_progress')";

pub(crate) fn search_import_holds(
    conn: &Connection,
    session: &str,
    include_source: bool,
) -> rusqlite::Result<bool> {
    let condition = if include_source {
        "(source_session=?1 OR destination_session=?1)"
    } else {
        "destination_session=?1"
    };
    conn.prepare_cached(&format!("SELECT EXISTS({ACTIVE_IMPORT} AND {condition})"))?
        .query_row([session], |row| row.get(0))
}

pub(crate) fn search_import_claims_destination(
    conn: &Connection,
    harness: &str,
    session: &str,
) -> rusqlite::Result<bool> {
    conn.prepare_cached(&format!(
        "SELECT EXISTS({ACTIVE_IMPORT} AND destination_session=?1 AND destination_harness=?2)"
    ))?
    .query_row(params![session, harness], |row| row.get(0))
}

/// A durable reservation counts even when the owner has committed no chat rows.
pub(super) fn claimed(conn: &Connection, source: &Source, id: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        &format!(
            "SELECT EXISTS({ACTIVE_IMPORT} AND destination_session=?1
        AND NOT (source_harness=?2 AND source_session=?3))"
        ),
        params![id, source.harness, source.session],
        |row| row.get(0),
    )
}

/// The condition on a record whose chat was deleted, by its agent's
/// retirement or with its project, and left nothing here but the tombstone.
/// Its source can then be imported again, as a new chat with an id of its
/// own. While the deletion runs, or after it failed, part of the chat can
/// still be here.
pub(super) fn chat_deleted() -> String {
    format!(
        "(mc_import_records.state = 'retired'
    AND NOT EXISTS (SELECT 1 FROM retire_chats
        WHERE retire_chats.session = mc_import_records.destination_session
          AND retire_chats.state IN {})
    AND NOT EXISTS (SELECT 1 FROM project_removal_chats
        WHERE project_removal_chats.session = mc_import_records.destination_session
          AND project_removal_chats.state = 'started'))",
        crate::retire::rows::UNFINISHED_DELETE_STATES
    )
}

/// The ids of deleted imported chats whose source was imported again: the
/// source's record then names only the newer chat, and a late repeat of the
/// earlier run must still not bring its chat back.
pub(crate) const DELETED_CHAT_PREFIX: &str = "import_deleted_chat:";

/// Refuse a run into a chat that was deleted here, and a source whose chat is
/// not deleted to its end. Otherwise the chat that the record names now, if
/// the source has one.
pub(super) fn retirement(
    conn: &Connection,
    request: &RunParams,
) -> Result<Option<String>, Refusal> {
    use crate::retire::rows::closed_sql;

    let deleted = chat_deleted();
    let (closed, recorded, deleted, closing): (bool, Option<String>, bool, bool) = conn
        .query_row(
            &format!(
                "SELECT {} OR EXISTS(SELECT 1 FROM schema_migrations_meta
                      WHERE key = '{DELETED_CHAT_PREFIX}' || ?1),
                    destination_session, coalesce({deleted}, 0),
                    coalesce(state='retired' OR {}, 0)
         FROM (SELECT 1) LEFT JOIN mc_import_records ON source_harness=?2 AND source_session=?3",
                closed_sql("?1"),
                closed_sql("destination_session")
            ),
            params![
                request.destination.session,
                request.source.harness,
                request.source.session
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .map_err(db_error)?;
    // A late repeat of the first import still names the chat it made. It must
    // not bring that chat back.
    let same_chat = recorded.as_deref() == Some(request.destination.session.as_str());
    match (closed, deleted) {
        (false, true) if !same_chat => Ok(None),
        (false, false) if !closing => Ok(recorded),
        _ => Err(chat_retired()),
    }
}

pub(super) fn reply(
    conn: &Connection,
    request: &RunParams,
) -> rusqlite::Result<Option<StoredReply>> {
    read_reply(
        conn,
        params![
            super::IMPORT_RUN,
            request.import_id,
            request.source.harness,
            request.source.session
        ],
    )
}

pub(super) fn project_reply(
    conn: &Connection,
    key: &ReplyKey,
) -> rusqlite::Result<Option<StoredReply>> {
    read_reply(
        conn,
        params![super::IMPORT_PROJECT, key.import_id, key.scope, ""],
    )
}

fn read_reply(
    conn: &Connection,
    key: impl rusqlite::Params,
) -> rusqlite::Result<Option<StoredReply>> {
    conn.query_row(
        "SELECT request_digest, reply FROM mc_import_replies WHERE op=?1
        AND import_id=?2 AND key_scope=?3 AND key_session=?4",
        key,
        |row| {
            Ok(StoredReply {
                digest: row.get(0)?,
                bytes: row.get(1)?,
            })
        },
    )
    .optional()
}

pub(super) fn store_project_reply(
    conn: &Connection,
    key: &ReplyKey,
    reply: &StoredReply,
) -> rusqlite::Result<()> {
    // Project replies contain only counts, and are not owned by a chat.
    store_reply(
        conn,
        params![
            super::IMPORT_PROJECT,
            key.import_id,
            key.scope,
            "",
            None::<&str>,
            reply.digest,
            reply.bytes
        ],
    )
}

fn store_reply(conn: &Connection, values: impl rusqlite::Params) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO mc_import_replies (op, import_id, key_scope, key_session,
        destination_session, request_digest, reply) VALUES (?1,?2,?3,?4,?5,?6,?7)",
        values,
    )
    .and_then(one)
}

pub(super) fn begin(conn: &Connection, request: &RunParams) -> rusqlite::Result<()> {
    let dest = &request.destination;
    let deleted = chat_deleted();
    conn.execute(
        &format!(
            "INSERT OR IGNORE INTO schema_migrations_meta(key, value)
             SELECT '{DELETED_CHAT_PREFIX}' || destination_session, '1' FROM mc_import_records
              WHERE source_harness=?1 AND source_session=?2 AND {deleted}"
        ),
        params![request.source.harness, request.source.session],
    )?;
    conn.execute(&format!("INSERT INTO mc_import_records (source_harness, source_session, destination_harness,
        destination_session, destination_runner, state, import_id, agent_id, session_ref, list_checksum)
        VALUES (?1,?2,?3,?4,?5,'in_progress',?6,?7,?8,?9)
        ON CONFLICT(source_harness, source_session) DO UPDATE SET
          destination_harness=excluded.destination_harness, destination_session=excluded.destination_session,
          destination_runner=excluded.destination_runner, import_id=excluded.import_id,
          agent_id=excluded.agent_id, session_ref=excluded.session_ref, list_checksum=excluded.list_checksum,
          state=excluded.state
        WHERE mc_import_records.state='in_progress' OR {deleted}"),
        params![request.source.harness, request.source.session, dest.harness, dest.session, dest.runner,
            request.import_id, request.agent_id, dest.session_ref, request.list.sha256]).and_then(one)
}

pub(super) fn finish(
    conn: &Connection,
    request: &RunParams,
    digest: &str,
    bytes: &[u8],
    mut durable: Durable,
) -> Result<(), Refusal> {
    durable.move_reply = Some(MoveReplyReceipt {
        checksum: digest.to_owned(),
        reply: std::str::from_utf8(bytes)
            .expect("encoded import reply is UTF-8")
            .to_owned(),
    });
    let encoded = serde_json::to_vec(&durable).map_err(internal)?;
    conn.execute(
        "UPDATE mc_import_records SET state='finishing', request_digest=?4, durable=?5, reply=?6
        WHERE source_harness=?1 AND source_session=?2 AND import_id=?3 AND state='in_progress'",
        params![
            request.source.harness,
            request.source.session,
            request.import_id,
            digest,
            encoded,
            bytes
        ],
    )
    .and_then(one)
    .map_err(db_error)
}

/// Complete only from the stored state, even in the original attempt. A
/// retry may no longer be able to read the list or build the same head.
pub(super) fn complete(
    conn: &mut Connection,
    store: &Store,
    record: &Record,
    now_ms: i64,
) -> Result<StoredReply, Refusal> {
    if !record.runner_known {
        return Err(internal("The finishing record has no destination runner."));
    }
    let destination = &record.target;
    if crate::retire::rows::closed_chat(conn, &destination.session).map_err(db_error)? {
        return Err(chat_retired());
    }
    let (digest, bytes, payload): (String, Vec<u8>, Vec<u8>) = conn
        .query_row(
            "SELECT request_digest, reply, durable FROM mc_import_records
         WHERE source_harness=?1 AND source_session=?2 AND state='finishing'",
            params![record.source.harness, record.source.session],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(db_error)?;
    let key = SessionRef::new(
        &destination.runner,
        &destination.harness,
        &destination.session,
    );
    let holders = store
        .session_holders(&destination.session)
        .map_err(internal)?;
    if holders
        .iter()
        .any(|(runner, harness)| runner != &destination.runner || harness != &destination.harness)
    {
        return Err(target_exists());
    }
    if !store.has_move_receipt(&key, &digest).map_err(internal)? {
        let durable: Durable = serde_json::from_slice(&payload).map_err(internal)?;
        if !durable
            .move_reply
            .as_ref()
            .is_some_and(|receipt| receipt.checksum == digest && receipt.reply.as_bytes() == bytes)
        {
            return Err(internal(
                "The finishing state does not carry its import receipt.",
            ));
        }
        if !store.save_for_move(&key, &durable).map_err(internal)? {
            return Err(target_exists());
        }
    }

    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    if crate::retire::rows::closed_chat(&tx, &destination.session).map_err(db_error)? {
        return Err(chat_retired());
    }
    tx.execute(
        "UPDATE mc_import_records SET state='done', completed_at_ms=?3,
        request_digest=NULL, durable=NULL, reply=NULL WHERE source_harness=?1 AND source_session=?2
        AND state='finishing'",
        params![record.source.harness, record.source.session, now_ms],
    )
    .and_then(one)
    .map_err(db_error)?;
    store_reply(
        &tx,
        params![
            super::IMPORT_RUN,
            record.import_id,
            record.source.harness,
            record.source.session,
            destination.session,
            digest,
            bytes
        ],
    )
    .map_err(db_error)?;
    tx.commit().map_err(db_error)?;
    Ok(StoredReply { digest, bytes })
}

fn one(changes: usize) -> rusqlite::Result<()> {
    if changes == 1 {
        Ok(())
    } else {
        Err(rusqlite::Error::QueryReturnedNoRows)
    }
}

pub(super) fn target_exists() -> Refusal {
    Refusal::new(
        "target_exists",
        "The destination already has state or context rows.",
        None,
    )
}

pub(super) fn chat_retired() -> Refusal {
    Refusal::new("chat_retired", "The destination chat was retired.", None)
}

pub(super) fn internal(error: impl std::fmt::Display) -> Refusal {
    Refusal::new(
        "internal",
        format!("Could not complete the chat import: {error}"),
        None,
    )
}

pub(super) fn db_error(error: rusqlite::Error) -> Refusal {
    if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) {
        Refusal::new(
            "busy",
            "The import store is busy.",
            Some(json!({"retry_after_ms": super::service::RETRY_AFTER_MS})),
        )
    } else {
        internal(error)
    }
}
