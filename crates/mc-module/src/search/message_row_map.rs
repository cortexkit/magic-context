//! Full-text rows and their map entries are written and removed as pairs in
//! one transaction. Moves and imports are the exception: their saved phases
//! can change the two separately while the chat is held, but when the
//! operation finishes every index row of that chat has a map entry and vice
//! versa. Older stores can still contain unmatched rows until upkeep repairs
//! them.

use std::collections::HashMap;
use std::sync::Arc;

use rusqlite::{params, Connection, OptionalExtension};

use crate::storage_name::{chat_stored_at, store_has_names, StorageId};

#[path = "message_row_map_cleanup.rs"]
pub(crate) mod cleanup;

/// Every row with a chat id has a map entry once legacy cleanup completes.
/// Rows with no chat id can remain; a held move or import repairs its own rows.
pub(crate) const CLEANUP_DONE: &str = "message_fts_rowid_cleanup_done";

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

pub(crate) fn cleanup_done(conn: &Connection) -> rusqlite::Result<bool> {
    conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM schema_migrations_meta WHERE key=?1)")?
        .query_row([CLEANUP_DONE], |row| row.get(0))
}

pub(crate) fn active_import_destination(
    conn: &Connection,
    session: &str,
) -> rusqlite::Result<bool> {
    crate::import::search_import_holds(conn, session, false)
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

// FTS5's content table has the chat and message number at c0 and c1. Its
// integer primary key is the FTS rowid; the query never reads the text column.
pub(super) const FIND_UNPAIRED: &str = "SELECT c.id, c.c0, CAST(c.c1 AS INTEGER)
    FROM message_history_fts_docsize d CROSS JOIN message_history_fts_content c
    WHERE c.id=d.id AND NOT EXISTS (SELECT 1 FROM message_fts_rowid_map m
        WHERE m.session_id=c.c0 AND m.message_ordinal=CAST(c.c1 AS INTEGER) AND m.fts_rowid=d.id)";

fn visit_strict_unpaired(
    conn: &Connection,
    held: bool,
    limit: i64,
    mut visit: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<()>,
) -> rusqlite::Result<i64> {
    // A move or import with a durable hold can leave a temporary hole below
    // the cursor between phases. Ordinary writers only remove holes.
    let first = if held {
        Some(i64::MIN)
    } else {
        cleanup::unscanned_start(conn)?
    };
    let mut visited = 0;
    if let Some(first) = first {
        let mut tail = conn.prepare_cached(&format!(
            "{FIND_UNPAIRED} AND d.id>=?1 ORDER BY d.id LIMIT ?2"
        ))?;
        let mut rows = tail.query(params![first, limit])?;
        while let Some(row) = rows.next()? {
            visit(row)?;
            visited += 1;
        }
    }
    if !held && visited < limit {
        let mut probe = conn.prepare_cached(&format!("{FIND_UNPAIRED} AND d.id=?1"))?;
        for id in cleanup::deferred_rowids(conn)? {
            if first.is_some_and(|first| id >= first) {
                continue;
            }
            let mut rows = probe.query([id])?;
            if let Some(row) = rows.next()? {
                visit(row)?;
                visited += 1;
                if visited == limit {
                    break;
                }
            }
        }
    }
    Ok(visited)
}
const STILL_UNMAPPED: &str = "rowid=?1 AND session_id=?2 AND CAST(message_ordinal AS INTEGER)=?3
    AND NOT EXISTS (SELECT 1 FROM message_fts_rowid_map
        WHERE session_id=?2 AND message_ordinal=?3 AND fts_rowid=?1)";

#[derive(Default)]
pub(in crate::search) struct LegacyIndex(HashMap<StorageId, LegacyRows>);

impl LegacyIndex {
    /// Once the paired writers are running, a legacy row can disappear or
    /// get a map entry. A move or import can temporarily unpair more rows,
    /// but its hold stays in place until it has paired them again.
    pub(super) fn read(conn: &Connection) -> rusqlite::Result<Self> {
        let read = conn.unchecked_transaction()?;
        let mut sessions: HashMap<String, Vec<(i64, i64)>> = HashMap::new();
        visit_strict_unpaired(&read, false, i64::MAX, |row| {
            let id = row.get::<_, i64>(0)?;
            if let (Ok(session), Some(number)) = (
                row.get_ref(1)?.as_str(),
                row.get::<_, Option<i64>>(2)?.filter(|&n| n > 0),
            ) {
                sessions
                    .entry(session.to_owned())
                    .or_default()
                    .push((number, id));
            }
            Ok(())
        })?;
        // A read snapshot publishes no index rows and should not be counted
        // by the transaction timing probes.
        read.rollback()?;
        Ok(Self(
            sessions
                .into_iter()
                .map(|(session, mut rows)| {
                    rows.sort_unstable();
                    (StorageId::stored(session), LegacyRows(rows.into()))
                })
                .collect(),
        ))
    }

    pub(super) fn for_chat(&self, id: &StorageId) -> LegacyRows {
        self.0.get(id).cloned().unwrap_or_default()
    }
}

#[derive(Clone, Default)]
pub(in crate::search) struct LegacyRows(Arc<[(i64, i64)]>);

impl LegacyRows {
    /// Ignore stale candidates before truncation uses the count to decide
    /// whether to queue another batch. The write still rechecks each row.
    pub(in crate::search) fn truncation_page(
        &self,
        conn: &Connection,
        chat: &StorageId,
        from: i64,
        limit: usize,
    ) -> rusqlite::Result<Self> {
        let start = self.0.partition_point(|&(number, _)| number < from);
        if start == self.0.len() {
            return Ok(Self::default());
        }
        let mut check = conn.prepare_cached(&format!(
            "SELECT EXISTS(SELECT 1 FROM message_history_fts WHERE {STILL_UNMAPPED})"
        ))?;
        let mut rows = Vec::new();
        for &(number, id) in &self.0[start..] {
            if check.query_row(params![id, chat, number], |r| r.get::<_, bool>(0))? {
                rows.push((number, id));
                if rows.len() > limit {
                    break;
                }
            }
        }
        Ok(Self(rows.into()))
    }

    pub(in crate::search) fn has_after(&self, through: i64) -> bool {
        self.0.last().is_some_and(|&(number, _)| number > through)
    }

    /// Delete only rows still belonging to this chat and number. A paged
    /// truncate can carry the rest into its next discovery.
    pub(in crate::search) fn delete(
        &self,
        conn: &Connection,
        chat: &StorageId,
        from: i64,
        through: i64,
        limit: usize,
    ) -> rusqlite::Result<(bool, bool)> {
        let start = self.0.partition_point(|&(number, _)| number < from);
        let end = self.0.partition_point(|&(number, _)| number <= through);
        if start == end {
            return Ok((false, false));
        }
        let mut delete = conn.prepare_cached(&format!(
            "DELETE FROM message_history_fts WHERE {STILL_UNMAPPED}"
        ))?;
        let mut changed = false;
        for &(number, id) in self.0[start..end].iter().take(limit) {
            changed |= delete.execute(params![id, chat, number])? > 0;
        }
        Ok((end - start > limit, changed))
    }
}

pub(crate) fn data_version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.pragma_query_value(None, "data_version", |row| row.get(0))
}
