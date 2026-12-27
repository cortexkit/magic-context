//! The name a chat's rows in the four large tables are stored under.
//!
//! A chat can switch from one harness to another. Its messages stay the
//! same, but the chat gets a new harness and session id. Its rows in
//! [`TABLES`] number in the tens of thousands, so a switch does not rename
//! them: they keep one storage name for good, and `chat_storage_names` says
//! which chat they belong to now. A chat without a row there is stored under
//! its own name. Every other table is keyed by the chat's current name.
//!
//! [`storage_of`] is the way from a chat to its rows and [`current_of`] the
//! way back. Code that reads or writes one of the four tables takes a
//! [`StorageName`] or its [`StorageId`], never a session id, so a caller that
//! did not ask does not compile.
//!
//! The name a chat had before a switch is *left behind*. It can still be
//! asked about: a late write, an erase of the old session. [`storage_of`]
//! then answers `None`, "nothing of yours is stored here", because the rows
//! belong to the chat that went on. Deleting through a left name must leave
//! them.
//!
//! Two of the four tables, the full-text index and its rowid map, have no
//! harness column. Rows of two harnesses under one session id can't be told
//! apart there, so a session id that holds one chat's rows holds no other
//! chat's: [`storage_of`] answers `None` for that id under every harness, and
//! [`set`] refuses to share it.

use rusqlite::{params, Connection, OptionalExtension};

/// The tables whose rows keep their chat's storage name.
pub(crate) const TABLES: [&str; 4] = [
    "message_history_fts",
    "message_fts_rowid_map",
    "message_history_source",
    "tags",
];

/// The session id half of a storage name, which is all the full-text index
/// and its rowid map know.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StorageId(String);

impl StorageId {
    /// The id of a chat whose rows are known to be stored under its own name.
    /// Ask [`storage_of`] for any other chat.
    pub fn own(session: &str) -> Self {
        Self(session.to_owned())
    }

    /// An id read from a row of one of [`TABLES`].
    pub(crate) fn stored(session: String) -> Self {
        Self(session)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl rusqlite::ToSql for StorageId {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        self.0.to_sql()
    }
}

/// The harness and session id a chat's rows are stored under, and the chat's
/// current id, for the reads that also need a row kept under the current name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageName {
    id: StorageId,
    harness: String,
    chat: String,
    /// Whether a mapping gave the name. Only a harness switch writes one, and
    /// a chat can't switch back to a name it left, so every chat that
    /// switched and kept its rows has one.
    switched: bool,
}

impl StorageName {
    /// The name of a chat whose rows are known to be stored under its own
    /// name. Ask [`storage_of`] for any other chat.
    pub fn own(harness: &str, session: &str) -> Self {
        Self {
            id: StorageId::own(session),
            harness: harness.to_owned(),
            chat: session.to_owned(),
            switched: false,
        }
    }

    pub fn id(&self) -> &StorageId {
        &self.id
    }

    /// The session id the rows carry.
    pub fn session(&self) -> &str {
        self.id.as_str()
    }

    /// The harness the rows carry.
    pub fn harness(&self) -> &str {
        &self.harness
    }

    /// The chat's current session id, for the tables a switch renames.
    pub fn chat(&self) -> &str {
        &self.chat
    }
}

pub(crate) const STORAGE_NAMES: &str = "chat_storage_names";

const MAPPED: &str = "SELECT storage_session_id, storage_harness FROM chat_storage_names
    WHERE session_id = ?1 AND harness = ?2";
const HOLDS_ANOTHER_CHAT: &str =
    "SELECT EXISTS(SELECT 1 FROM chat_storage_names WHERE storage_session_id = ?1)";

/// Where the rows of the chat `harness`/`session` are, or `None` when that
/// name was left behind by a switch and its rows belong to another chat.
/// One or two index lookups. Ask in the transaction that uses the answer: a
/// switch in another process can change it between two.
pub fn storage_of(
    conn: &Connection,
    harness: &str,
    session: &str,
) -> rusqlite::Result<Option<StorageName>> {
    let mapped = conn
        .prepare_cached(MAPPED)?
        .query_row([session, harness], |row| {
            Ok(StorageName {
                id: StorageId(row.get(0)?),
                harness: row.get(1)?,
                chat: session.to_owned(),
                switched: true,
            })
        })
        .optional()?;
    if mapped.is_some() {
        return Ok(mapped);
    }
    let left: bool = conn
        .prepare_cached(HOLDS_ANOTHER_CHAT)?
        .query_row([session], |row| row.get(0))?;
    Ok((!left).then(|| StorageName::own(harness, session)))
}

/// The chat, as `(harness, session)`, whose rows are stored under this name:
/// the way back for a hit that came out of one of [`TABLES`]. A name without
/// a mapping is the chat's own.
pub fn current_of(
    conn: &Connection,
    storage_harness: &str,
    storage_session: &str,
) -> rusqlite::Result<(String, String)> {
    Ok(conn
        .prepare_cached(
            "SELECT harness, session_id FROM chat_storage_names
              WHERE storage_session_id = ?1 AND storage_harness = ?2",
        )?
        .query_row([storage_session, storage_harness], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?
        .unwrap_or_else(|| (storage_harness.to_owned(), storage_session.to_owned())))
}

/// [`current_of`] for a row of a table without a harness column. `None` when
/// no mapping names the id, so its rows belong to the chat of that id.
pub(crate) fn chat_stored_at(
    conn: &Connection,
    id: &StorageId,
) -> rusqlite::Result<Option<(String, String)>> {
    conn.prepare_cached(
        "SELECT harness, session_id FROM chat_storage_names
          WHERE storage_session_id = ?1 ORDER BY storage_harness LIMIT 1",
    )?
    .query_row([id], |row| Ok((row.get(0)?, row.get(1)?)))
    .optional()
}

/// Every id under which the chat id `session` has rows, whatever its
/// harness, for the deletes and checks that cover a whole chat id: the
/// storage id of each of its mappings, and the id itself unless another chat
/// is stored there.
pub(crate) fn ids_of_chat(conn: &Connection, session: &str) -> rusqlite::Result<Vec<StorageId>> {
    let mut ids: Vec<StorageId> = conn
        .prepare_cached(
            "SELECT DISTINCT storage_session_id FROM chat_storage_names WHERE session_id = ?1",
        )?
        .query_map([session], |row| row.get(0).map(StorageId))?
        .collect::<rusqlite::Result<_>>()?;
    let left: bool = conn
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM chat_storage_names
              WHERE storage_session_id = ?1 AND session_id <> ?1)",
        )?
        .query_row([session], |row| row.get(0))?;
    let own = StorageId::own(session);
    if !left && !ids.contains(&own) {
        ids.push(own);
    }
    Ok(ids)
}

/// The highest number below the chat's dirty mark, or the highest there is
/// when it has none.
///
/// The indexer marks the number from which a chat's rows are out of date
/// (`message_history_index.dirty_floor_ordinal`, 0 for none), then deletes
/// the rows from there and reads the messages again. Until then the rows
/// above can name messages the chat no longer has. A harness switch, which
/// compares a chat with its rows, asks this for every chat; a search or a
/// date asks [`rows_through`].
pub(crate) fn clean_through(conn: &Connection, name: &StorageName) -> rusqlite::Result<i64> {
    let dirty: Option<i64> = conn
        .prepare_cached(
            "SELECT dirty_floor_ordinal FROM message_history_index WHERE session_id = ?1",
        )?
        .query_row([name.chat()], |row| row.get(0))
        .optional()?;
    Ok(dirty
        .filter(|&dirty| dirty > 0)
        .map_or(i64::MAX, |dirty| dirty - 1))
}

/// The highest number at which a search or a date may take a stored row for
/// one of the chat's messages.
///
/// A harness switch sets the dirty mark for the messages it wrote into the
/// new harness, and until the indexer has removed the old rows their numbers
/// and ids can belong to other messages. So nothing above the mark is taken.
/// A chat that never switched has no limit: a mark can stand there for good,
/// because the old plugin sets it before a write and only opening the chat
/// again clears it, and its rows are its own messages all the same.
pub(crate) fn rows_through(conn: &Connection, name: &StorageName) -> rusqlite::Result<i64> {
    if name.switched {
        clean_through(conn, name)
    } else {
        Ok(i64::MAX)
    }
}

/// [`rows_through`] for a reader that knows only the stored id. Some of them
/// also read stores that were never upgraded.
pub(crate) fn rows_through_id(conn: &Connection, id: &StorageId) -> rusqlite::Result<i64> {
    if !store_has_names(conn)? {
        return Ok(i64::MAX);
    }
    let Some((harness, chat)) = chat_stored_at(conn, id)? else {
        return Ok(i64::MAX);
    };
    clean_through(
        conn,
        &StorageName {
            id: id.clone(),
            harness,
            chat,
            switched: true,
        },
    )
}

/// Whether the store has the mapping at all. Commands that read a store
/// without upgrading it can meet an older one, where every chat is stored
/// under its own name.
pub fn store_has_names(conn: &Connection) -> rusqlite::Result<bool> {
    conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'chat_storage_names')",
    )?
    .query_row([], |row| row.get(0))
}

pub(crate) fn refused(why: String) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
        Some(why),
    )
}

/// Record, in the caller's transaction, that the rows of the chat `current`
/// (`(harness, session)`) are stored under `storage`. Its earlier mapping is
/// replaced; naming its own name removes it. Fails when another chat is
/// stored under that session id, when a chat of another harness has rows
/// there ([`other_harness_at`]), or when the name is a chat whose rows are
/// themselves stored elsewhere: pass on what [`storage_of`] answered for the
/// name being left, after [`clear`]ing that name's mapping.
pub fn set(tx: &Connection, current: (&str, &str), storage: &StorageName) -> rusqlite::Result<()> {
    let (harness, session) = current;
    if storage.harness() == harness && storage.session() == session {
        return clear(tx, current);
    }
    if [harness, session, storage.harness(), storage.session()]
        .iter()
        .any(|part| part.trim().is_empty())
    {
        return Err(refused("storage_name_invalid: a chat name is empty".into()));
    }
    let taken: bool = tx
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM chat_storage_names
              WHERE storage_session_id = ?1 AND NOT (session_id = ?2 AND harness = ?3))",
        )?
        .query_row(params![storage.id(), session, harness], |row| row.get(0))?;
    if taken {
        return Err(refused(format!(
            "storage_name_taken: another chat's rows are stored under {}/{}",
            storage.harness(),
            storage.session()
        )));
    }
    let moved_on: bool = tx
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM chat_storage_names WHERE session_id = ?1 AND harness = ?2)",
        )?
        .query_row([storage.session(), storage.harness()], |row| row.get(0))?;
    if moved_on {
        return Err(refused(format!(
            "storage_name_mapped: the rows of {}/{} are stored under another name",
            storage.harness(),
            storage.session()
        )));
    }
    if other_harness_at(tx, current, storage)? {
        return Err(refused(format!(
            "storage_name_shared: a chat of another harness has rows under the session id {}",
            storage.session()
        )));
    }
    tx.prepare_cached(
        "INSERT INTO chat_storage_names (session_id, harness, storage_session_id, storage_harness)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (session_id, harness) DO UPDATE
            SET storage_session_id = excluded.storage_session_id,
                storage_harness = excluded.storage_harness",
    )?
    .execute(params![session, harness, storage.id(), storage.harness()])?;
    Ok(())
}

/// Whether a chat of another harness has rows under the session id of
/// `storage`, the storage name of the chat `current`. Sharing the id would
/// hide that chat's messages and delete them with this one's.
///
/// No index leads from a harness to its rows, and this is asked under the
/// write lock, so it looks at few rows: the indexing progress, one per id,
/// and every message and tag at the first and at the last number. Two chats
/// that use one id share the progress, and each either counts its messages
/// from one or goes on after the other's, so one of these places shows both.
/// Rows of another harness that lie only in the middle are not seen here. A
/// harness switch has looked at every row before, in its check
/// ([`rows_of_another_harness`]). `session_meta` is no evidence: the plugin
/// can create a chat's row there without saying its harness.
pub(crate) fn other_harness_at(
    conn: &Connection,
    current: (&str, &str),
    storage: &StorageName,
) -> rusqlite::Result<bool> {
    // The progress is kept under the chat's current name.
    let owner: Option<String> = conn
        .prepare_cached("SELECT harness FROM message_history_index WHERE session_id = ?1")?
        .query_row([storage.id()], |row| row.get(0))
        .optional()?;
    if owner.is_some_and(|owner| {
        owner != storage.harness() && (owner.as_str(), storage.session()) != current
    }) {
        return Ok(true);
    }
    for (table, number) in [
        ("message_history_source", "message_ordinal"),
        ("tags", "tag_number"),
    ] {
        for order in ["ASC", "DESC"] {
            let other: bool = conn
                .prepare_cached(&format!(
                    "SELECT EXISTS(SELECT 1 FROM {table} WHERE session_id = ?1 AND harness <> ?2
                        AND {number} = (SELECT {number} FROM {table}
                             WHERE session_id = ?1 AND {number} IS NOT NULL
                             ORDER BY {number} {order} LIMIT 1))"
                ))?
                .query_row(params![storage.id(), storage.harness()], |row| row.get(0))?;
            if other {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// [`other_harness_at`] by reading every message and tag stored under the
/// name, for a caller that holds no lock.
pub(crate) fn rows_of_another_harness(
    conn: &Connection,
    storage: &StorageName,
) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM message_history_source WHERE session_id = ?1 AND harness <> ?2)
             OR EXISTS(SELECT 1 FROM tags WHERE session_id = ?1 AND harness <> ?2)",
        params![storage.id(), storage.harness()],
        |row| row.get(0),
    )
}

/// Remove the mapping of the chat `current` (`(harness, session)`), in the
/// transaction that deletes its last rows or gives its storage name to the
/// chat's next name.
pub fn clear(tx: &Connection, current: (&str, &str)) -> rusqlite::Result<()> {
    let (harness, session) = current;
    tx.prepare_cached("DELETE FROM chat_storage_names WHERE session_id = ?1 AND harness = ?2")?
        .execute([session, harness])?;
    Ok(())
}

/// Remove every mapping of the chat id `session`, in the transaction that
/// ends the delete of the whole id. Returns how many there were.
pub(crate) fn clear_chat_id(tx: &Connection, session: &str) -> rusqlite::Result<usize> {
    tx.prepare_cached("DELETE FROM chat_storage_names WHERE session_id = ?1")?
        .execute([session])
}

#[cfg(test)]
#[path = "storage_name_tests.rs"]
pub(crate) mod tests;

#[cfg(test)]
#[path = "storage_name_chat_tests.rs"]
pub(crate) mod chat_tests;
