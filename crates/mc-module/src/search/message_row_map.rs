//! Full-text rows and their map entries are written and removed as pairs in
//! one transaction. Moves and imports are the exception: their saved phases
//! can change the two separately while the chat is held, but when the
//! operation finishes every index row of that chat has a map entry and vice
//! versa. Older stores can still contain unmatched rows until upkeep repairs
//! them.

use rusqlite::{params, Connection, OptionalExtension};

use crate::storage_name::{chat_stored_at, store_has_names, StorageId};

#[path = "message_row_map_cleanup.rs"]
pub(crate) mod cleanup;

/// Every row with a chat id has a map entry once legacy cleanup completes.
pub(crate) use crate::context_migrations::storage_names_121::CLEANUP_DONE;

pub(crate) fn backfill_complete(conn: &Connection) -> rusqlite::Result<bool> {
    Ok(conn
        .query_row(
            "SELECT completed FROM message_fts_rowid_map_backfill_state WHERE id=1",
            [],
            |row| row.get::<_, bool>(0),
        )
        .optional()?
        .unwrap_or(false))
}

use crate::context_db::message_index::visit_strict_unpaired;
pub(crate) use crate::context_db::message_index::{cleanup_done, LegacyRows};

pub(crate) fn active_import_destination(
    conn: &Connection,
    session: &str,
) -> rusqlite::Result<bool> {
    mc_db::import_holds::search_import_holds(conn, session, false)
}

/// The rowids of the full-text rows stored under `id` that the map lacks, or
/// `None` when no proof can be made.
pub(crate) fn session_unmapped(
    conn: &Connection,
    id: &StorageId,
) -> rusqlite::Result<Option<std::sync::Arc<[i64]>>> {
    let _snapshot = conn
        .is_autocommit()
        .then(|| conn.unchecked_transaction())
        .transpose()?;
    if !backfill_complete(conn)? {
        return Ok(None);
    }
    let held = has_unpaired_phases(conn, id)?;
    if !held && cleanup_done(conn)? {
        return Ok(Some(std::sync::Arc::from([])));
    }
    let mut rowids = Vec::new();
    let limit = super::UNMAPPED_LIMIT as i64;
    let visited = visit_strict_unpaired(conn, held, limit + 1, |row| {
        if row
            .get_ref(1)?
            .as_str()
            .is_ok_and(|owner| owner == id.as_str())
        {
            rowids.push(row.get(0)?);
        }
        Ok(())
    })?;
    if visited > limit {
        return Ok(None);
    }
    rowids.sort_unstable();
    Ok(Some(rowids.into()))
}

pub(super) fn stable_pairs(conn: &Connection, id: &StorageId) -> rusqlite::Result<bool> {
    // A held chat can temporarily have unmatched index rows even after the
    // store's legacy cleanup finishes.
    Ok(cleanup_done(conn)? && !has_unpaired_phases(conn, id)?)
}

/// Whether an unfinished move plan or import of the chat stored under `id`
/// (a hold) can leave unmatched rows now.
/// A hold names the chat it holds, not the name the rows are stored under.
fn has_unpaired_phases(conn: &Connection, id: &StorageId) -> rusqlite::Result<bool> {
    let held = |session: &str| -> rusqlite::Result<bool> {
        Ok(
            !crate::retire::rows::unfinished_plans(conn, session)?.is_empty()
                || active_import_destination(conn, session)?,
        )
    };
    if held(id.as_str())? {
        return Ok(true);
    }
    // A move is planned on the store as it is, before it is upgraded.
    if !store_has_names(conn)? {
        return Ok(false);
    }
    chat_stored_at(conn, id)?.map_or(Ok(false), |(_, session)| held(&session))
}

const MAP_HAS_NUMBER: &str = "SELECT EXISTS(SELECT 1 FROM message_fts_rowid_map
    WHERE session_id=?1 AND message_ordinal=?2)";

pub(super) fn has_number(conn: &Connection, id: &StorageId, number: i64) -> rusqlite::Result<bool> {
    conn.prepare_cached(MAP_HAS_NUMBER)?
        .query_row(params![id, number], |row| row.get(0))
}

pub(super) const DELETE_MAPPED: &str = "DELETE FROM message_history_fts
    WHERE rowid IN (SELECT fts_rowid FROM message_fts_rowid_map
                    WHERE session_id=?1 AND message_ordinal BETWEEN ?2 AND ?3)
      AND session_id=?1 AND CAST(message_ordinal AS INTEGER) BETWEEN ?2 AND ?3";

pub(in crate::search) fn delete_mapped(
    conn: &Connection,
    id: &StorageId,
    from: i64,
    through: i64,
) -> rusqlite::Result<bool> {
    let args = params![id, from, through];
    let text = conn.prepare_cached(DELETE_MAPPED)?.execute(args)?;
    let map = conn
        .prepare_cached(
            "DELETE FROM message_fts_rowid_map
            WHERE session_id=?1 AND message_ordinal BETWEEN ?2 AND ?3",
        )?
        .execute(args)?;
    Ok(text + map > 0)
}

pub(super) use crate::context_db::message_index::FIND_UNPAIRED;

pub(crate) fn data_version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.pragma_query_value(None, "data_version", |row| row.get(0))
}
