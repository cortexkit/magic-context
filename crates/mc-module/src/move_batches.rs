//! Durable, ordered write plans for an offline session move in a shared store.
//!
//! Discovery and number conversion run without a write lock. Before changing
//! session rows, the complete plan is staged in metadata in small transactions.
//! Each application transaction consumes consecutive plan units and advances
//! its cursor atomically. A retry reads saved targets, never partially converted
//! rows. Commit groups grow by measured write time and yield between locks.

use rusqlite::types::{ToSqlOutput, ValueRef};
use rusqlite::{
    params, params_from_iter, Connection, OptionalExtension, ToSql, TransactionBehavior,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::cell::{Cell, RefCell};

use crate::storage_name::{StorageId, StorageName};

mod checkpoints;
mod fts;
mod scores;

pub(crate) use checkpoints::Writer;
pub(crate) use scores::REKEY as REKEY_SCORES;

#[cfg(test)]
type BeforeMoveStart = Box<dyn FnOnce()>;

#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_MOVE_START: RefCell<Option<BeforeMoveStart>> = const { RefCell::new(None) };
    pub(crate) static AFTER_STAGE_CHECKSUM: RefCell<Option<BeforeMoveStart>> = const { RefCell::new(None) };
    pub(crate) static BEFORE_DISCARD_TAKEOVER: RefCell<Option<BeforeMoveStart>> = const { RefCell::new(None) };
}
/// How long one write transaction of the mover keeps adding work; the
/// install's lock measurement reports it beside its transactions.
#[cfg(all(test, feature = "context-db-timing"))]
pub(crate) use checkpoints::WRITE_WINDOW;

/// The mover's write window, for tests that hold other writers to it.
#[cfg(test)]
pub(crate) fn write_window() -> std::time::Duration {
    checkpoints::WRITE_WINDOW
}
pub(crate) use fts::ordinal_update;
pub(crate) use fts::{
    body_bytes as fts_body_bytes, DELETE as FTS_DELETE, PHASE as FTS_PHASE,
    PUBLIC_UPDATE as FTS_PUBLIC_ORDINAL_UPDATE, REKEY as FTS_REKEY,
    REKEY_CONTENT as FTS_REKEY_CONTENT,
};

const BATCH_WRITES: usize = 32;
const DISCOVERY_ROWS: usize = 512;

#[cfg(test)]
thread_local! {
    static UNCAPPED_TEXT: Cell<bool> = const { Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn as_uncapped_text_mover<T>(run: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            UNCAPPED_TEXT.set(false);
        }
    }
    assert!(!UNCAPPED_TEXT.replace(true));
    let _reset = Reset;
    run()
}

fn text_limit() -> usize {
    #[cfg(test)]
    if UNCAPPED_TEXT.get() {
        return usize::MAX;
    }
    crate::search::messages::INDEX_TEXT_BYTES
}

// Tests can fix the write-loop clock; production always reads the real clock.
#[cfg(not(test))]
pub(crate) fn write_window_open(started: std::time::Instant) -> bool {
    started.elapsed() < checkpoints::WRITE_WINDOW
}

#[cfg(test)]
pub(crate) fn write_window_open(started: std::time::Instant) -> bool {
    crate::move_in::tests::writer::write_window_open(started, checkpoints::WRITE_WINDOW)
}

pub(crate) fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Use the map and any missing rowids found by comparing it to the FTS5
/// row-size table. Walk rowid pages when that check cannot establish coverage.
pub(crate) fn message_rows(
    conn: &Connection,
    id: &StorageId,
) -> rusqlite::Result<Vec<(i64, String)>> {
    // Deleting or counting these rows does not need the message position.
    // Columns in the full-text index are untyped and can hold non-integers.
    Ok(discover_message_rows(conn, id, false, false)?
        .0
        .into_iter()
        .map(|row| (row.id, row.mid))
        .collect())
}

pub(crate) fn message_rows_with_positions(
    conn: &Connection,
    id: &StorageId,
) -> rusqlite::Result<Vec<SearchRow>> {
    discover_message_rows(conn, id, true, false).map(|(rows, _)| rows)
}

/// Rowids of the chat's search rows and of unowned rows encountered by the
/// legacy walk. The retire reports the latter once across its whole round.
pub(crate) fn message_rowids_for_retire(
    conn: &Connection,
    id: &StorageId,
) -> rusqlite::Result<(Vec<i64>, Vec<i64>)> {
    let (rows, unowned) = discover_message_rows(conn, id, false, false)?;
    Ok((rows.into_iter().map(|row| row.id).collect(), unowned))
}

fn discover_message_rows(
    conn: &Connection,
    id: &StorageId,
    with_positions: bool,
    with_body: bool,
) -> rusqlite::Result<(Vec<SearchRow>, Vec<i64>)> {
    // Read the map and its coverage result in the same snapshot.
    let snapshot = conn
        .is_autocommit()
        .then(|| conn.unchecked_transaction())
        .transpose()?;
    let ordinal = if with_positions {
        "message_ordinal"
    } else {
        "0"
    };
    let body_bytes = if with_body {
        "COALESCE(length(CAST(content AS BLOB)),0)"
    } else {
        "0"
    };
    use crate::search::messages::row_map::session_unmapped;
    if let Some(extra) = session_unmapped(conn, id)? {
        let ordinal = if with_positions {
            "f.message_ordinal"
        } else {
            "0"
        };
        let columns = format!("f.rowid, f.message_id, {ordinal}, {body_bytes}");
        let mut found: Vec<_> = conn
            .prepare(&format!(
                "SELECT {columns} FROM message_fts_rowid_map m CROSS JOIN message_history_fts f
             WHERE m.session_id=?1 AND f.session_id=?1 AND f.rowid=m.fts_rowid"
            ))?
            .query_map([id], SearchRow::read_body)?
            .collect::<Result<_, _>>()?;
        if !extra.is_empty() {
            let mut probe = conn.prepare(&format!(
                "SELECT {columns} FROM message_history_fts f WHERE f.session_id=?1 AND f.rowid=?2"
            ))?;
            for rowid in extra.iter() {
                found.extend(
                    probe
                        .query_row(params![id, rowid], SearchRow::read_body)
                        .optional()?,
                );
            }
        }
        found.sort_unstable_by_key(|row| row.id);
        found.dedup_by_key(|row| row.id);
        return Ok((found, Vec::new()));
    }
    drop(snapshot);
    let mut found = Vec::new();
    let mut unowned = Vec::new();
    let mut cursor = i64::MIN;
    let mut relation = ">=";
    loop {
        let mut statement = conn.prepare(&format!(
             "SELECT rowid, message_id, {ordinal}, session_id,
                     CASE WHEN session_id=?2 THEN {body_bytes} ELSE 0 END
              FROM message_history_fts WHERE rowid {relation} ?1 ORDER BY rowid LIMIT {DISCOVERY_ROWS}"))?;
        let mut page = statement.query(params![cursor, id])?;
        let mut advanced = false;
        while let Some(row) = page.next()? {
            advanced = true;
            cursor = row.get(0)?;
            let owner = row.get_ref(3)?;
            match owner.as_str() {
                Ok(owner) if owner == id.as_str() => found.push(SearchRow {
                    id: cursor,
                    // Legacy discovery tolerates a non-text message id;
                    // mapped discovery still requires text from the writer.
                    mid: row.get_ref(1)?.as_str().unwrap_or_default().to_owned(),
                    ordinal: row.get::<_, Option<_>>(2)?.unwrap_or_default(),
                    body_bytes: crate::store::read_unsigned(row, 4)?,
                }),
                Ok(_) => (),
                Err(_) if owner == rusqlite::types::ValueRef::Null => (),
                Err(_) => unowned.push(cursor),
            }
        }
        if !advanced {
            break;
        }
        relation = ">";
    }
    Ok((found, unowned))
}

pub(crate) const MAPPED_FTS_EXISTS: &str = "SELECT EXISTS(
    SELECT 1 FROM message_fts_rowid_map m CROSS JOIN message_history_fts f
    WHERE m.session_id=?1 AND f.rowid=m.fts_rowid AND f.session_id=?1)";
pub(crate) fn message_rows_exist(conn: &Connection, id: &StorageId) -> rusqlite::Result<bool> {
    let _snapshot = conn
        .is_autocommit()
        .then(|| conn.unchecked_transaction())
        .transpose()?;
    if conn.query_row(MAPPED_FTS_EXISTS, [id], |row| row.get::<_, bool>(0))? {
        return Ok(true);
    }
    match crate::search::messages::row_map::session_unmapped(conn, id)? {
        Some(extra) => Ok(!extra.is_empty()),
        None => conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM message_history_fts WHERE session_id=?1)",
            [id],
            |row| row.get(0),
        ),
    }
}

pub(crate) struct SearchRow {
    pub(crate) id: i64,
    pub(crate) mid: String,
    pub(crate) ordinal: i64,
    pub(crate) body_bytes: usize,
}

impl SearchRow {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            mid: row.get::<_, Option<_>>(1)?.unwrap_or_default(),
            ordinal: row.get::<_, Option<_>>(2)?.unwrap_or_default(),
            body_bytes: 0,
        })
    }

    fn read_body(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        let mut found = Self::read(row)?;
        found.body_bytes = crate::store::read_unsigned(row, 3)?;
        Ok(found)
    }
}

/// Include rows displaced from the rowid map by an index replacement.
pub(crate) fn all_message_rows(
    conn: &Connection,
    id: &StorageId,
) -> rusqlite::Result<Vec<SearchRow>> {
    message_rows_with_positions(conn, id)
}

pub(crate) fn all_message_rows_for_rewrite(
    conn: &Connection,
    id: &StorageId,
) -> rusqlite::Result<Vec<SearchRow>> {
    discover_message_rows(conn, id, true, true).map(|(rows, _)| rows)
}

#[cfg(test)]
mod message_discovery_tests {
    use super::*;
    use crate::search::messages::row_map_tests::assert_fts_seeks;

    fn store(completed: bool) -> Connection {
        let conn = crate::context_db::ContextDb::fresh_in_memory();
        conn.execute(
            "UPDATE message_fts_rowid_map_backfill_state SET completed=?1",
            [completed],
        )
        .unwrap();
        conn.execute_batch("INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content) VALUES
            (10,'chat','first',1,'user','first'), (12,'chat','second',2,'user','second'),
            (14,'elsewhere','third',1,'user','other chat');
            INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid) VALUES ('chat',1,10),('elsewhere',1,14);").unwrap();
        conn
    }

    #[test]
    fn move_count_uses_rowid_seeks_for_mapped_and_unmapped_rows() {
        for completed in [true, false] {
            let mut conn = store(completed);
            let found = assert_fts_seeks(&mut conn, true, |conn| {
                all_message_rows(conn, &StorageId::own("chat")).unwrap()
            });
            assert_eq!(found.iter().map(|r| r.id).collect::<Vec<_>>(), [10, 12]);
        }
    }

    #[test]
    fn move_rewrite_sizes_mapped_and_unmapped_rows_by_rowid() {
        for completed in [true, false] {
            let mut conn = store(completed);
            let found = assert_fts_seeks(&mut conn, true, |conn| {
                all_message_rows_for_rewrite(conn, &StorageId::own("chat")).unwrap()
            });
            assert_eq!(
                found
                    .into_iter()
                    .map(|r| (r.id, r.body_bytes))
                    .collect::<Vec<_>>(),
                [(10, 5), (12, 6)]
            );
        }
    }

    #[test]
    fn mapped_and_unmapped_ownership_evidence_uses_only_rowid_seeks() {
        let mut conn = store(true);
        assert_fts_seeks(&mut conn, true, |conn| {
            assert!(message_rows_exist(conn, &StorageId::own("chat")).unwrap());
            assert!(message_rows_exist(conn, &StorageId::own("elsewhere")).unwrap());
            conn.execute(
                "DELETE FROM message_fts_rowid_map WHERE session_id='chat'",
                [],
            )
            .unwrap();
            assert!(message_rows_exist(conn, &StorageId::own("chat")).unwrap());
            assert!(!message_rows_exist(conn, &StorageId::own("absent")).unwrap());
        });
    }

    #[test]
    fn erase_discovers_and_deletes_legacy_text_without_a_predicate_scan() {
        check_removal(false);
    }

    #[test]
    fn retire_discovers_and_deletes_legacy_text_without_a_predicate_scan() {
        check_removal(true);
    }

    fn check_removal(retire: bool) {
        for completed in [true, false] {
            let mut conn = store(completed);
            assert_fts_seeks(&mut conn, true, |conn| {
                if retire {
                    crate::retire::delete::delete_session(
                        conn,
                        crate::retire::delete::Target {
                            session: "chat",
                            agent: "fixture-agent",
                        },
                    )
                    .unwrap();
                } else {
                    crate::retire::delete::erase_chat(conn, "chat", "mock".to_owned(), None)
                        .unwrap();
                }
            });
            let rowid: i64 = conn
                .query_row("SELECT rowid FROM message_history_fts", [], |r| r.get(0))
                .unwrap();
            assert_eq!(rowid, 14);
            assert_eq!(
                conn.query_row("SELECT fts_rowid FROM message_fts_rowid_map", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                14
            );
        }
    }
}

pub(crate) fn search_source_rows(
    conn: &Connection,
    name: &StorageName,
) -> rusqlite::Result<Vec<SearchRow>> {
    conn.prepare("SELECT rowid, message_id, message_ordinal FROM message_history_source WHERE session_id = ?1 AND harness = ?2")?
        .query_map(params![name.id(), name.harness()], SearchRow::read)?.collect()
}

pub(crate) const SEARCH_SKIP_ROWS: &str = "SELECT key,value FROM schema_migrations_meta
    WHERE key>=?1 AND key<?2 ORDER BY key";
pub(crate) use crate::metadata_keys::move_batches::SEARCH_SKIP_PREFIX;

pub(crate) fn search_skip_bounds(session: &str) -> (String, String) {
    let prefix = format!("{SEARCH_SKIP_PREFIX}[{}", serde_json::json!(session));
    // The comma terminates the first array member. Its byte successor gives
    // the exclusive end of the range regardless of the session's contents.
    (format!("{prefix},"), format!("{prefix}-"))
}

pub(crate) fn session_tables(conn: &Connection) -> Result<Vec<String>, String> {
    session_id_tables(conn, true).map_err(|e| e.to_string())
}

pub(crate) fn session_id_tables(
    conn: &Connection,
    require_harness: bool,
) -> rusqlite::Result<Vec<String>> {
    conn.prepare(
        "SELECT m.name FROM sqlite_master m WHERE m.type='table'
        AND EXISTS(SELECT 1 FROM pragma_table_info(m.name) WHERE name='session_id')
        AND (NOT ?1 OR EXISTS(SELECT 1 FROM pragma_table_info(m.name) WHERE name='harness'))
        ORDER BY m.name",
    )
    .and_then(|mut s| s.query_map([require_harness], |r| r.get(0))?.collect())
}

/// Use a session index when one exists. Virtual tables have no ordinary
/// session index, so discover them by bounded rowid pages, never a predicate
/// scan of the full-text virtual table for every write batch.
pub(crate) fn harness_rows(
    conn: &Connection,
    table: &str,
    session: &str,
) -> Result<Vec<(i64, String)>, String> {
    let indexed: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_index_list(?1) l
        JOIN pragma_index_info(l.name) i WHERE i.seqno=0 AND i.name='session_id' AND l.partial=0)",
            params![table],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    let table = quoted(table);
    if indexed {
        return conn
            .prepare(&format!(
                "SELECT rowid, harness FROM {table} WHERE session_id=?1 ORDER BY rowid"
            ))
            .and_then(|mut s| {
                s.query_map(params![session], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect()
            })
            .map_err(|e| e.to_string());
    }
    let mut found = Vec::new();
    let mut cursor = i64::MIN;
    let mut relation = ">=";
    loop {
        let rows: Vec<(i64,String,String)> = conn.prepare(&format!("SELECT rowid,session_id,harness FROM {table} WHERE rowid {relation} ?1 ORDER BY rowid LIMIT {DISCOVERY_ROWS}"))
            .and_then(|mut s| s.query_map(params![cursor], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?.collect()).map_err(|e| e.to_string())?;
        if rows.is_empty() {
            break;
        }
        cursor = rows.last().unwrap().0;
        relation = ">";
        found.extend(
            rows.into_iter()
                .filter(|(_, owner, _)| owner == session)
                .map(|(id, _, harness)| (id, harness)),
        );
    }
    Ok(found)
}

#[derive(Serialize, Deserialize)]
struct Write {
    sql: String,
    args: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    warm: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Batch {
    phase: String,
    writes: Vec<Write>,
}

#[derive(Default)]
pub(crate) struct Plan {
    phase: RefCell<String>,
    batches: RefCell<Vec<Batch>>,
    last_batch_text: Cell<usize>,
    moved_times: RefCell<std::collections::BTreeMap<i64, u64>>,
    stretch_coordinates: RefCell<std::collections::BTreeMap<i64, StretchCoordinates>>,
    /// The chat ids the plan moves rows out of or into.
    guarded: RefCell<Vec<String>>,
    cleanup_revision: Cell<Option<i64>>,
}

pub(crate) const CLEANUP_CHANGED: &str =
    "move_plan_changed: message index cleanup changed the offline plan";

/// The field of a plan's progress record naming the chat ids it re-keys
/// ([`Plan::guard`]).
pub(crate) const GUARD: &str = "retire_guard";

#[cfg(test)]
thread_local! {
    /// A measurement's switch to run plans without the retire's
    /// bookkeeping, to compare its cost: no guard check, no plan named, no
    /// counter bumped, no `retire_guard` member.
    static WITHOUT_RETIRE_BOOKKEEPING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run this thread's plans with (`true`) or without the retire's
/// bookkeeping, for a cost measurement.
#[cfg(test)]
pub(crate) fn set_retire_bookkeeping(on: bool) {
    WITHOUT_RETIRE_BOOKKEEPING.with(|off| off.set(!on));
}

/// Whether plans keep the retire's bookkeeping; always in the product.
fn retire_bookkeeping() -> bool {
    #[cfg(test)]
    return !WITHOUT_RETIRE_BOOKKEEPING.with(std::cell::Cell::get);
    #[cfg(not(test))]
    true
}

/// Refuse to go on when a retire has closed one of the plan's chat ids, and
/// tell a retire that a plan is at work: a plan re-keys rows of a chat id
/// (out of it or into it), and a retire deletes everything under an id. If
/// both ran at once, rows could leave a chat being deleted and escape the
/// delete, or arrive in a closed id. Checked in the same transaction as each
/// guarded write, so SQLite orders it against the retire's decision
/// transaction, which refuses while an unfinished plan names the id
/// ([`crate::retire::rows::unfinished_plans`]).
fn check_retire_and_bump_epoch(tx: &Connection, guarded: &[String]) -> Result<(), String> {
    if !retire_bookkeeping() {
        return Ok(());
    }
    check_retire_ids(tx, guarded)?;
    crate::retire::rows::bump_plan_epoch(tx).map_err(|e| e.to_string())
}

fn check_retire_ids(conn: &Connection, guarded: &[String]) -> Result<(), String> {
    for session in guarded {
        check_retire_closed(conn, session)?;
    }
    Ok(())
}

const STAGE_REPLACED: &str = "move_plan_changed: another mover replaced this staged plan";

fn check_stage(tx: &Connection, key: &str, staged: &str, ids: &[String]) -> Result<(), String> {
    // Scratch writes and changing an already held plan to applying move no
    // chat rows and create or release no hold. Read the closed marks under
    // the write lock; the epoch is for hold and replay writes, not scratch.
    check_retire_ids(tx, ids)?;
    check_stage_record(tx, key, staged)
}

fn check_stage_record(conn: &Connection, key: &str, staged: &str) -> Result<(), String> {
    if raw_record(conn, key)?.as_deref() != Some(staged) {
        return Err(STAGE_REPLACED.into());
    }
    Ok(())
}

pub(crate) fn check_retire_closed(conn: &Connection, session: &str) -> Result<(), String> {
    if crate::retire::rows::closed_chat(conn, session).map_err(|e| e.to_string())? {
        return Err(format!(
            "session_retired: {session} was closed by a retire of its agent; nothing was moved"
        ));
    }
    Ok(())
}

/// The chat ids a staged plan's record names.
pub(crate) fn guarded_of(record: &Value) -> Vec<String> {
    record[GUARD]
        .as_array()
        .map(|ids| {
            ids.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

type StretchCoordinates = (i64, i64, String);

impl Plan {
    pub(crate) fn note_stretch_coordinates(
        &self,
        index: i64,
        first: i64,
        last: i64,
        fingerprint: String,
    ) {
        self.stretch_coordinates
            .borrow_mut()
            .insert(index, (first, last, fingerprint));
    }

    pub(crate) fn stretch_coordinates(&self, index: i64) -> Option<StretchCoordinates> {
        self.stretch_coordinates.borrow().get(&index).cloned()
    }

    pub(crate) fn note_moved_time(&self, ordinal: i64, time: Option<i64>) {
        if let Some(time) = time.filter(|time| *time > 0) {
            self.moved_times.borrow_mut().insert(ordinal, time as u64);
        }
    }

    pub(crate) fn moved_times(
        &self,
    ) -> impl std::ops::Deref<Target = std::collections::BTreeMap<i64, u64>> + '_ {
        self.moved_times.borrow()
    }

    /// Name the chat ids this plan moves rows out of or into: the source and
    /// the destination. The plan is refused while a retire has closed one
    /// of them ([`guard_check`]).
    pub(crate) fn guard(&self, sessions: &[&str]) {
        let mut guarded = self.guarded.borrow_mut();
        for session in sessions {
            if !session.trim().is_empty() && !guarded.iter().any(|known| known == session) {
                guarded.push((*session).to_owned());
            }
        }
    }

    pub(crate) fn phase(&self, phase: &str) {
        *self.phase.borrow_mut() = phase.into();
    }

    /// Record bound values rather than interpolating data into SQL. Plans use
    /// only text, integer and null values; blobs never need to be copied.
    pub(crate) fn execute(&self, sql: &str, args: &[&dyn ToSql]) -> rusqlite::Result<usize> {
        self.push(sql, args, None, None)
    }

    pub(crate) fn execute_rekey(
        &self,
        sql: &str,
        warm: &str,
        args: &[&dyn ToSql],
    ) -> rusqlite::Result<usize> {
        self.push(sql, args, None, Some(warm))
    }

    pub(crate) fn execute_search(
        &self,
        sql: &str,
        args: &[&dyn ToSql],
        body_bytes: usize,
    ) -> rusqlite::Result<usize> {
        self.push(sql, args, Some(body_bytes), None)
    }

    fn push(
        &self,
        sql: &str,
        args: &[&dyn ToSql],
        body_bytes: Option<usize>,
        warm: Option<&str>,
    ) -> rusqlite::Result<usize> {
        let args = args
            .iter()
            .map(|arg| {
                let value = arg.to_sql()?;
                let value = match &value {
                    ToSqlOutput::Borrowed(value) => *value,
                    ToSqlOutput::Owned(value) => ValueRef::from(value),
                    _ => return Err(rusqlite::Error::InvalidQuery),
                };
                match value {
                    ValueRef::Null => Ok(Value::Null),
                    ValueRef::Integer(n) => Ok(n.into()),
                    ValueRef::Text(text) => Ok(String::from_utf8_lossy(text).into_owned().into()),
                    _ => Err(rusqlite::Error::InvalidQuery),
                }
            })
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let phase = self.phase.borrow();
        let mut batches = self.batches.borrow_mut();
        if batches.last().is_none_or(|batch| {
            batch.phase != *phase
                || warm.is_some()
                || batch
                    .writes
                    .last()
                    .is_some_and(|write| write.warm.is_some())
                || batch.writes.len() == BATCH_WRITES
                || body_bytes.is_some_and(|bytes| {
                    self.last_batch_text.get().saturating_add(bytes) > text_limit()
                })
        }) {
            batches.push(Batch {
                phase: phase.clone(),
                writes: Vec::new(),
            });
            self.last_batch_text.set(0);
        }
        if let Some(bytes) = body_bytes {
            self.last_batch_text
                .set(self.last_batch_text.get().saturating_add(bytes));
        }
        batches.last_mut().unwrap().writes.push(Write {
            sql: sql.into(),
            args,
            warm: warm.map(str::to_owned),
        });
        Ok(0)
    }

    pub(crate) fn stage(
        self,
        conn: &mut Connection,
        key: &str,
        record: Value,
    ) -> Result<(), String> {
        self.stage_inner(conn, key, record, None)
    }

    pub(crate) fn watch_cleanup(&self, conn: &Connection) -> Result<(), String> {
        let revision = crate::search::messages::row_map::cleanup::revision(conn)
            .map_err(|error| error.to_string())?;
        self.cleanup_revision.set(Some(revision));
        Ok(())
    }

    pub(crate) fn stage_guarded(
        self,
        conn: &mut Connection,
        key: &str,
        record: Value,
        activate: &Activate<'_>,
    ) -> Result<(), String> {
        self.stage_inner(conn, key, record, Some(activate))
    }

    fn stage_inner(
        self,
        conn: &mut Connection,
        key: &str,
        mut record: Value,
        activate: Option<&Activate<'_>>,
    ) -> Result<(), String> {
        let batches = self.batches.into_inner();
        let guarded = self.guarded.into_inner();
        let total = batches.len();
        if activate.is_none() && retire_bookkeeping() {
            record[GUARD] = guarded.clone().into();
        }
        record["state"] = "staging".into();
        record["batches"] = batches.len().into();
        record["next"] = 0.into();
        record["stage_token"] = stage_token(conn)?.into();
        let stage_bytes = record.to_string();
        // An incomplete staging pass has changed no session rows and can be
        // rebuilt. Publish 'applying' only after every batch is durable.
        let mut writer = checkpoints::Writer::new(conn)?;
        let replaced = writer.transaction("stage/start", |tx| {
            if activate.is_some() {
                check_retire_ids(tx, &guarded)?;
                if crate::move_batches::record(tx, key)?.is_some() {
                    return Err("move_plan_changed: another mover is using this plan key".into());
                }
                save(tx, key, &record)?;
                return Ok(false);
            } else {
                check_retire_and_bump_epoch(tx, &guarded)?;
                if retire_bookkeeping() {
                    crate::retire::rows::name_plan(tx, &guarded, key).map_err(|e| e.to_string())?;
                }
                // A new plan has no old names to release. Only look up the
                // previous record when the insert does not take. Cleanup
                // can fill a missing rowid-map entry before the plan takes
                // its hold. Check the revision in the write that saves it.
                let revision = self.cleanup_revision.get();
                let revision_key = crate::search::messages::row_map::cleanup::REVISION;
                let inserted = tx.execute(
                    "INSERT INTO schema_migrations_meta(key,value) SELECT ?1,?2
                     WHERE ?3 IS NULL OR COALESCE((SELECT CAST(value AS INTEGER) FROM schema_migrations_meta WHERE key=?4),0)=?3
                     ON CONFLICT(key) DO NOTHING",
                    params![key, stage_bytes, revision, revision_key],
                ).map_err(|error| error.to_string())?;
                if inserted > 0 {
                    return Ok(false);
                }
                let Some(prior) = crate::move_batches::record(tx, key)? else {
                    return Err(CLEANUP_CHANGED.into());
                };
                if prior["state"] == "staging" {
                    let updated = tx.execute(
                        "UPDATE schema_migrations_meta SET value=?2 WHERE key=?1 AND
                         (?3 IS NULL OR COALESCE((SELECT CAST(value AS INTEGER) FROM schema_migrations_meta WHERE key=?4),0)=?3)",
                        params![key, stage_bytes, revision, revision_key],
                    ).map_err(|error| error.to_string())?;
                    if updated == 0 {
                        return Err(CLEANUP_CHANGED.into());
                    }
                    // A replacement may name fewer chats than the old plan.
                    // Release the names that the replacement won't carry.
                    let current = guarded_of(&record);
                    let mut removed = guarded_of(&prior);
                    removed.retain(|id| !current.contains(id));
                    release_progress_names(tx, key, &removed)?;
                    return Ok(true);
                }
            }
            Err("move_plan_changed: another mover already started this plan".into())
        })?;
        if replaced {
            // A replacement may need fewer batches. Only trim the previous
            // attempt's suffix while we still own the staging record.
            trim_replaced_batches(&mut writer, key, &stage_bytes, total)?;
        }
        let mut source = batches.into_iter().enumerate();
        let mut pending = std::collections::VecDeque::new();
        let mut staged = 0;
        let mut checksum = Sha256::new();
        while staged < total {
            let limit = writer.limit("stage/batch");
            while pending.len() < limit {
                let Some((index, batch)) = source.next() else {
                    break;
                };
                let body = serde_json::to_string(&batch).map_err(|e| e.to_string())?;
                hash_frame(&mut checksum, body.as_bytes());
                pending.push_back((index, body));
            }
            let result = writer.grouped("stage/batch", |tx| {
                check_stage(tx, key, &stage_bytes, &guarded)?;
                let started = std::time::Instant::now();
                let mut count = 0;
                while count < limit && (count == 0 || write_window_open(started)) {
                    let Some((index, body)) = pending.pop_front() else {
                        break;
                    };
                    tx.execute(
                        "INSERT OR REPLACE INTO schema_migrations_meta(key,value) VALUES (?1,?2)",
                        params![batch_key(key, index), body],
                    )
                    .map_err(|e| e.to_string())?;
                    count += 1;
                }
                #[cfg(test)]
                crate::move_in::tests::replay_work::stage(count);
                Ok(count)
            });
            match result {
                Ok(count) => staged += count,
                Err(error) => {
                    if error.starts_with("session_retired:") {
                        drop(writer);
                        discard_staging(conn, key, Some(&record))?;
                    }
                    return Err(error);
                }
            }
        }
        let staged_record = record.clone();
        record["state"] = "applying".into();
        record
            .as_object_mut()
            .expect("move progress is an object")
            .remove("stage_token");
        let expected = checksum.finalize();
        #[cfg(test)]
        if let Some(hook) = BEFORE_MOVE_START.with_borrow_mut(Option::take) {
            hook();
        }
        let content = check_staged_content(&writer, key, &stage_bytes, total, expected);
        #[cfg(test)]
        if content.is_ok() {
            if let Some(hook) = AFTER_STAGE_CHECKSUM.with_borrow_mut(Option::take) {
                hook();
            }
        }
        let activated = content.and_then(|()| {
            writer.transaction("stage/ready", |tx| {
                check_stage(tx, key, &stage_bytes, &guarded)?;
                check_staged_batch_count(tx, key, total)?;
                if let Some(activate) = activate {
                    if retire_bookkeeping() {
                        crate::retire::rows::bump_plan_epoch(tx).map_err(|e| e.to_string())?;
                    }
                    activate(tx)?;
                    // Retire deletes by chat id. Name both chats in its
                    // index as the move starts so neither can be deleted.
                    if retire_bookkeeping() {
                        crate::retire::rows::name_plan(tx, &guarded, key)
                            .map_err(|e| e.to_string())?;
                    }
                }
                save(tx, key, &record)
            })
        });
        if let Err(error) = activated {
            drop(writer);
            if error != STAGE_REPLACED
                && (activate.is_some()
                    || error.starts_with("move_plan_changed:")
                    || error.starts_with("session_retired:"))
            {
                // A missing batch may be the result of a concurrent discard.
                // Both discards check the record in every transaction, so
                // neither can erase scratch of the next attempt.
                discard_staging(conn, key, Some(&staged_record))?;
            }
            return Err(error);
        }
        writer.finish()?;
        drop(writer);
        replay(conn, key, activate.is_none())?;
        Ok(())
    }
}

fn trim_replaced_batches(
    writer: &mut Writer<'_>,
    key: &str,
    staged: &str,
    total: usize,
) -> Result<(), String> {
    let (first, end) = batch_bounds(key);
    let obsolete = {
        let mut statement = writer.prepare(
            "SELECT key FROM schema_migrations_meta WHERE key >= ?1 AND key < ?2 AND length(key) = length(?3)
             AND substr(key,-8) GLOB '[0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9]' ORDER BY key",
        ).map_err(|error| error.to_string())?;
        let keys = statement
            .query_map(params![batch_key(key, total), end, first], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|error| error.to_string())?;
        keys.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| error.to_string())?
    };
    if obsolete.is_empty() {
        return Ok(());
    }
    let before = enable_overwriting(writer)?;
    let trimmed = (|| {
        for batch in obsolete {
            writer.transaction("stage/discard", |tx| {
                // This attempt named its chats at stage/start. As long as
                // it still owns the record, a retire cannot close them.
                check_stage_record(tx, key, staged)?;
                tx.execute("DELETE FROM schema_migrations_meta WHERE key=?1", [&batch])
                    .map_err(|error| error.to_string())?;
                Ok(())
            })?;
        }
        Ok(())
    })();
    restore_overwriting(writer, before, trimmed)
}

fn enable_overwriting(conn: &Connection) -> Result<i64, String> {
    let before: i64 = conn
        .pragma_query_value(None, "secure_delete", |row| row.get(0))
        .map_err(|error| error.to_string())?;
    conn.pragma_update(None, "secure_delete", 1)
        .map_err(|error| error.to_string())?;
    Ok(before)
}

fn restore_overwriting<T>(
    conn: &Connection,
    before: i64,
    result: Result<T, String>,
) -> Result<T, String> {
    let restored = conn
        .pragma_update(None, "secure_delete", before)
        .map_err(|error| error.to_string());
    let value = result?;
    restored?;
    Ok(value)
}

type Activate<'a> = dyn Fn(&Connection) -> Result<(), String> + 'a;

fn stage_token(conn: &Connection) -> Result<String, String> {
    conn.query_row("SELECT hex(randomblob(16))", [], |row| row.get(0))
        .map_err(|error| error.to_string())
}

fn check_staged_content(
    conn: &Connection,
    key: &str,
    staged: &str,
    total: usize,
    expected: sha2::digest::Output<Sha256>,
) -> Result<(), String> {
    // Hash the actual batch values in a read snapshot. The write phase
    // verifies ownership again; a competing writer must change the token
    // before it touches batches, so hashing need not hold up other writers.
    let read = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Deferred)
        .map_err(|error| error.to_string())?;
    check_stage_record(&read, key, staged)?;
    if staged_checksum(&read, key, total)? != expected {
        return Err("move_plan_changed: the staged batches do not match this request".into());
    }
    read.commit().map_err(|error| error.to_string())
}

pub(crate) const STAGED_BATCH_COUNT: &str = "SELECT count(*) FROM schema_migrations_meta INDEXED BY sqlite_autoindex_schema_migrations_meta_1
    WHERE key >= ?1 AND key < ?2 AND length(key) = length(?1)
    AND substr(key,-8) GLOB '[0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9]'";

fn check_staged_batch_count(tx: &Connection, key: &str, total: usize) -> Result<(), String> {
    let staged: usize = tx
        .query_row(
            STAGED_BATCH_COUNT,
            params![batch_key(key, 0), batch_key(key, total)],
            |row| crate::store::read_unsigned(row, 0),
        )
        .map_err(|error| error.to_string())?;
    if staged != total {
        return Err("move_plan_changed: the staged batch count is wrong".into());
    }
    Ok(())
}

fn staged_checksum(
    conn: &Connection,
    key: &str,
    total: usize,
) -> Result<sha2::digest::Output<Sha256>, String> {
    let first = batch_key(key, 0);
    let last = batch_key(key, total);
    let mut statement = conn
        .prepare(
            "SELECT key,value FROM schema_migrations_meta WHERE key>=?1 AND key<?2 AND length(key)=length(?1) ORDER BY key",
        )
        .map_err(|error| error.to_string())?;
    let mut rows = statement
        .query(params![first, last])
        .map_err(|error| error.to_string())?;
    let mut hash = Sha256::new();
    let mut index = 0;
    while let Some(row) = rows.next().map_err(|error| error.to_string())? {
        let name = row
            .get_ref(0)
            .map_err(|error| error.to_string())?
            .as_str()
            .map_err(|error| error.to_string())?;
        if name != batch_key(key, index) {
            return Err("move_plan_changed: a staged batch is missing".into());
        }
        let body = row.get_ref(1).map_err(|error| error.to_string())?;
        hash_frame(
            &mut hash,
            body.as_str().map_err(|error| error.to_string())?.as_bytes(),
        );
        index += 1;
    }
    if index != total {
        return Err("move_plan_changed: the staged batch count is wrong".into());
    }
    Ok(hash.finalize())
}

pub(crate) fn hash_frame(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

/// Staging never changes chat rows. Discard only the incomplete plan we
/// observed, and never an applying plan another mover has since started.
pub(crate) fn discard_staging(
    conn: &mut Connection,
    key: &str,
    expected: Option<&Value>,
) -> Result<u64, String> {
    let before = enable_overwriting(conn)?;
    let discarded = discard_staging_overwriting(conn, key, expected);
    restore_overwriting(conn, before, discarded)
}

fn discard_staging_overwriting(
    conn: &mut Connection,
    key: &str,
    expected: Option<&Value>,
) -> Result<u64, String> {
    let Some(prior_bytes) = raw_record(conn, key)? else {
        return Ok(0);
    };
    let mut prior = parse_record(key, &prior_bytes)?;
    if prior["state"] != "staging" || expected.is_some_and(|expected| expected != &prior) {
        return Ok(0);
    }
    #[cfg(test)]
    if let Some(hook) = BEFORE_DISCARD_TAKEOVER.with_borrow_mut(Option::take) {
        hook();
    }
    // Change the token before touching batches. A stager paused before any
    // of its writes will then see that it no longer owns them.
    prior["stage_token"] = stage_token(conn)?.into();
    let owned = prior.to_string();
    let claimed = transaction(conn, "stage/discard/takeover", |tx| {
        if raw_record(tx, key)?.as_deref() != Some(&prior_bytes) {
            return Ok(false);
        }
        tx.execute(
            "UPDATE schema_migrations_meta SET value=?2 WHERE key=?1",
            params![key, owned],
        )
        .map_err(|error| error.to_string())?;
        Ok(true)
    })?;
    if !claimed {
        return Ok(0);
    }
    let (start, end) = batch_bounds(key);
    let mut total = 0;
    loop {
        let (more, removed) = transaction(conn, "stage/discard", |tx| {
            if raw_record(tx, key)?.as_deref() != Some(&owned) {
                return Ok((false, 0));
            }
            let deleted = tx.execute(
                "DELETE FROM schema_migrations_meta INDEXED BY sqlite_autoindex_schema_migrations_meta_1
                 WHERE key>=?1 AND key<?2 AND length(key)=length(?1)
                 AND substr(key,-8) GLOB '[0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9]'
                 AND key <= COALESCE((
                     SELECT key FROM schema_migrations_meta INDEXED BY sqlite_autoindex_schema_migrations_meta_1
                     WHERE key>=?1 AND key<?2 AND length(key)=length(?1)
                     AND substr(key,-8) GLOB '[0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9]'
                     ORDER BY key LIMIT 1 OFFSET 31
                 ), ?2)", params![start, end],
            ).map_err(|error| error.to_string())?;
            if deleted == 0 {
                let removed = tx
                    .execute("DELETE FROM schema_migrations_meta WHERE key=?1", [key])
                    .map_err(|error| error.to_string())?;
                if removed > 0 {
                    release_progress_names(tx, key, &guarded_of(&prior))?;
                }
                return Ok((false, removed));
            }
            Ok((true, deleted))
        })?;
        total += removed as u64;
        if !more {
            return Ok(total);
        }
    }
}

/// A retired-chat decision may have skipped the fallback move lookup while
/// this name was indexed. Invalidate that decision when removing the name.
pub(crate) fn release_progress_names(
    tx: &Connection,
    key: &str,
    ids: &[String],
) -> Result<(), String> {
    use crate::retire::rows;

    if rows::unname_plan_if_present(tx, ids, key).map_err(|error| error.to_string())? {
        rows::bump_plan_epoch(tx).map_err(|error| error.to_string())?;
    }
    Ok(())
}

pub(crate) use crate::metadata_keys::move_batches::BATCH_PREFIX;

fn batch_key(key: &str, index: usize) -> String {
    format!("{BATCH_PREFIX}{key}:{index:08}")
}

/// Indexed bounds for the batches of one progress key. A matching row
/// must also have the same length as the lower bound and an eight-digit
/// suffix, so another chat's id cannot masquerade as a batch number.
pub(crate) fn batch_bounds(key: &str) -> (String, String) {
    let start = batch_key(key, 0);
    let end = format!("{}:", &start[..start.len() - 8]);
    (start, end)
}

pub(crate) fn erase_plan_batches(tx: &Connection, key: &str) -> rusqlite::Result<u64> {
    let (start, end) = batch_bounds(key);
    tx.execute(
        "DELETE FROM schema_migrations_meta INDEXED BY sqlite_autoindex_schema_migrations_meta_1 WHERE key>=?1 AND key<?2 AND length(key)=length(?1)
                AND substr(key,-8) GLOB '[0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9]'",
        params![start, end],
    )
    .map(|rows| rows as u64)
}

pub(crate) fn has_plan_batches(conn: &Connection, key: &str) -> rusqlite::Result<bool> {
    let (start, end) = batch_bounds(key);
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM schema_migrations_meta INDEXED BY sqlite_autoindex_schema_migrations_meta_1
         WHERE key>=?1 AND key<?2 AND length(key)=length(?1)
         AND substr(key,-8) GLOB '[0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9]')",
        params![start, end], |row| row.get(0),
    )
}

pub(crate) enum OrphanBatches {
    Removed(u64),
    PlanAppeared,
    ChatOpen,
}

/// A batch under a closed source chat's exact key cannot be live without
/// a progress record. Check both facts before overwriting its bytes.
pub(crate) fn erase_orphan_batches(
    conn: &mut Connection,
    key: &str,
    chat: &str,
) -> Result<OrphanBatches, String> {
    let before = enable_overwriting(conn)?;
    let removed = transaction(conn, "retire/orphan_batches", |tx| {
        if !crate::retire::rows::closed_chat(tx, chat).map_err(|error| error.to_string())? {
            return Ok(OrphanBatches::ChatOpen);
        }
        if raw_record(tx, key)?.is_some() {
            return Ok(OrphanBatches::PlanAppeared);
        }
        erase_plan_batches(tx, key)
            .map(OrphanBatches::Removed)
            .map_err(|error| error.to_string())
    });
    restore_overwriting(conn, before, removed)
}

#[cfg(test)]
pub(crate) fn saved_unit_count(conn: &Connection, key: &str) -> rusqlite::Result<i64> {
    let first = batch_key(key, 0);
    let prefix = &first[..first.len() - 8];
    conn.query_row(
        "SELECT count(*) FROM schema_migrations_meta WHERE substr(key,1,length(?1))=?1",
        [prefix],
        |row| row.get(0),
    )
}

#[cfg(test)]
pub(crate) fn saved_unit_json(conn: &Connection, key: &str, index: usize) -> Value {
    record(conn, &batch_key(key, index)).unwrap().unwrap()
}

#[cfg(test)]
pub(crate) fn replace_saved_unit_json(conn: &Connection, key: &str, index: usize, unit: &Value) {
    save(conn, &batch_key(key, index), unit).unwrap();
}

pub(crate) use mc_db::local_moves::record;
use mc_db::local_moves::{parse_record, raw_record};

fn save(conn: &Connection, key: &str, record: &Value) -> Result<(), String> {
    conn.execute(
        "INSERT OR REPLACE INTO schema_migrations_meta(key,value) VALUES (?1,?2)",
        params![key, record.to_string()],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// A runner retry must find every remaining batch before it applies one.
pub(crate) fn validate_runner_resume(
    conn: &Connection,
    key: &str,
    progress: &Value,
) -> Result<(), String> {
    match progress["state"].as_str() {
        Some("done") => Ok(()),
        Some("applying") => {
            let total = progress["batches"]
                .as_u64()
                .ok_or("move_progress_invalid: batches")? as usize;
            let next = progress["next"]
                .as_u64()
                .ok_or("move_progress_invalid: next")? as usize;
            if next > total {
                return Err("move_progress_invalid: cursor is past its batches".into());
            }
            for index in next..total {
                let batch = read_batch(conn, key, index)
                    .map_err(|error| format!("move_progress_invalid: batch {index}: {error}"))?;
                if batch
                    .writes
                    .iter()
                    .flat_map(|write| &write.args)
                    .any(|arg| !arg.is_null() && !arg.is_string() && arg.as_i64().is_none())
                {
                    return Err(format!(
                        "move_progress_invalid: unsupported argument in batch {index}"
                    ));
                }
            }
            Ok(())
        }
        _ => Err("move_progress_invalid: runner move state".into()),
    }
}

/// False means staging was interrupted: it is safe to rediscover original
/// rows. Legacy checksum-only records already describe a completed move.
pub(crate) fn resume(conn: &mut Connection, key: &str) -> Result<bool, String> {
    replay(conn, key, true)
}

/// A name-changing move keeps its retire hold until the final fences, not
/// just until replay consumes the last batch. Replay cannot refuse it.
pub(crate) fn resume_guarded(conn: &mut Connection, key: &str) -> Result<bool, String> {
    replay(conn, key, false)
}

fn replay(
    conn: &mut Connection,
    key: &str,
    check_retire_during_replay: bool,
) -> Result<bool, String> {
    let Some(mut progress) = record(conn, key)? else {
        return Ok(false);
    };
    if progress["state"] == "staging" {
        return Ok(false);
    }
    if progress["state"] != "applying" {
        return Ok(true);
    }
    let total = progress["batches"]
        .as_u64()
        .ok_or("move_progress_invalid: batches")? as usize;
    let mut next = progress["next"]
        .as_u64()
        .ok_or("move_progress_invalid: next")? as usize;
    // A retry may follow a global schema migration. Saved absolute ordinals
    // are still valid, but their physical FTS update path must be revalidated.
    let ordinal_update = fts::ordinal_update(conn).map_err(|e| e.to_string())?;
    let guarded = guarded_of(&progress);
    let mut writer = checkpoints::Writer::new(conn)?;
    let mut pending = std::collections::VecDeque::<ReplayBatch>::new();
    let mut loaded = next;
    let mut unsized_units = 0;
    while next < total {
        if pending.is_empty() {
            pending.push_back(ReplayBatch::read(&writer, key, loaded, ordinal_update)?);
            loaded += 1;
        }
        let phase = pending.front().unwrap().batch.phase.clone();
        if phase != FTS_PHASE {
            log_unsized_search_units(std::mem::take(&mut unsized_units));
        }
        let unsized_first = pending.front().unwrap().unsized_fts;
        let adaptive_limit = writer.limit(&phase);
        let mut limit = 0;
        let mut body_bytes = 0usize;
        while limit < adaptive_limit {
            if pending.len() == limit && loaded < total {
                pending.push_back(ReplayBatch::read(&writer, key, loaded, ordinal_update)?);
                loaded += 1;
            }
            let Some(unit) = pending.get(limit).filter(|unit| unit.batch.phase == phase) else {
                break;
            };
            let proposed = body_bytes.saturating_add(unit.body_bytes);
            if limit != 0 && (unit.unsized_fts || proposed > text_limit()) {
                break;
            }
            // A unit is already durable: replay cannot split it even when
            // its text has grown or it was cut by a build without a byte cap.
            limit += 1;
            body_bytes = proposed;
            // Older SQL may have no known byte cost. Keep that saved unit
            // atomic, without a cap inside it, just as before byte sizing.
            // It gets its own transaction even beside a unit with zero bytes.
            if unit.unsized_fts {
                break;
            }
        }
        let expected = progress.clone();
        let completed = writer.grouped(&phase, |tx| {
            if record(tx, key)?.as_ref() != Some(&expected) {
                return Err("move_in_progress: another mover advanced the session; retry".into());
            }
            if check_retire_during_replay {
                check_retire_and_bump_epoch(tx, &guarded)?;
            }
            let started = std::time::Instant::now();
            let mut count = 0;
            while count < limit && (count == 0 || write_window_open(started)) {
                let unit = pending.pop_front().unwrap();
                #[cfg(any(test, feature = "context-db-timing"))]
                let mut sizes = unit.write_sizes.into_iter();
                let ReplayBatch { index, batch, .. } = unit;
                #[cfg(test)]
                crate::move_in::tests::replay_work::apply(
                    &phase,
                    batch
                        .writes
                        .iter()
                        .map(|write| (write.sql.as_str(), write.args.as_slice())),
                );
                for mut write in batch.writes {
                    #[cfg(any(test, feature = "context-db-timing"))]
                    let measured_bytes = sizes.next();
                    if write.sql == REKEY_SCORES {
                        let late = scores::rekey(tx, &write.args)?;
                        if late > 0 {
                            progress["carried_score_selections"] = late.into();
                        }
                        continue;
                    }
                    if fts::is_ordinal_update(&write.sql) {
                        write.sql = fts::replay_ordinal_update(&write.sql, ordinal_update).into();
                    } else if let Some(sql) = fts::split_rekey(&write.sql) {
                        write.sql = sql.into();
                    }
                    let args = write.args.into_iter().map(|value| match value {
                        Value::Null => rusqlite::types::Value::Null,
                        Value::Number(n) => rusqlite::types::Value::Integer(n.as_i64().unwrap()),
                        Value::String(s) => rusqlite::types::Value::Text(s),
                        _ => unreachable!("plan values are text, integer or null"),
                    });
                    let matched = tx
                        .prepare_cached(&write.sql)
                        .and_then(|mut s| s.execute(params_from_iter(args)))
                        .map_err(|e| e.to_string())?;
                    #[cfg(any(test, feature = "context-db-timing"))]
                    if let Some(bytes) = measured_bytes.filter(|_| matched != 0) {
                        crate::search_write_timing::replay_write(matched, bytes);
                    }
                    if matched == 0 && search_phase(&phase) {
                        // Keep the observation with the replay cursor, so a
                        // retry cannot lose it after committing this batch.
                        progress["source_advanced"] = true.into();
                    }
                }
                tx.execute(
                    "DELETE FROM schema_migrations_meta WHERE key=?1",
                    params![batch_key(key, index)],
                )
                .map_err(|e| e.to_string())?;
                count += 1;
            }
            progress["next"] = (next + count).into();
            save(tx, key, &progress)?;
            Ok(count)
        })?;
        unsized_units += usize::from(unsized_first);
        next += completed;
    }
    log_unsized_search_units(unsized_units);
    progress["state"] = "done".into();
    writer.transaction("finish", |tx| {
        if check_retire_during_replay && retire_bookkeeping() {
            // The install also clears the destination's runner state. Its
            // receiver releases the claim only after that separate write.
            if !key.starts_with(crate::agent_data::install::KEY_PREFIX) {
                crate::retire::rows::unname_plan(tx, &guarded, key).map_err(|e| e.to_string())?;
            }
            crate::retire::rows::bump_plan_epoch(tx).map_err(|e| e.to_string())?;
        }
        save(tx, key, &progress)
    })?;
    writer.finish()?;
    Ok(true)
}

fn log_unsized_search_units(unsized_unit_count: usize) {
    // Earlier runs may have committed and removed units before interruption.
    // Count only units replayed by this invocation, not the whole move.
    if unsized_unit_count > 0 {
        tracing::info!(
            unsized_unit_count,
            "ck-mc move-in: this run replayed older search units without a text-size estimate"
        );
    }
}

struct ReplayBatch {
    index: usize,
    batch: Batch,
    body_bytes: usize,
    unsized_fts: bool,
    #[cfg(any(test, feature = "context-db-timing"))]
    write_sizes: Vec<usize>,
}

impl ReplayBatch {
    fn read(
        conn: &Connection,
        key: &str,
        index: usize,
        ordinal_update: &'static str,
    ) -> Result<Self, String> {
        let _read = crate::harness_switch::timing::start(crate::harness_switch::timing::Part::Plan);
        let batch = read_batch(conn, key, index)?;
        let mut body_bytes = 0usize;
        let mut unsized_fts = false;
        #[cfg(any(test, feature = "context-db-timing"))]
        let mut write_sizes = Vec::new();
        for write in &batch.writes {
            if let Some(sql) = &write.warm {
                warm_rows(conn, sql, &write.args).map_err(|error| error.to_string())?;
            }
        }
        if batch.phase == FTS_PHASE {
            for write in &batch.writes {
                let bytes = fts::replay_body_bytes(conn, &write.sql, &write.args, ordinal_update)?;
                unsized_fts |= bytes.is_none();
                // Unknown sizes are not estimates of actual text worked.
                let bytes = bytes.unwrap_or(0);
                body_bytes = body_bytes.saturating_add(bytes);
                #[cfg(any(test, feature = "context-db-timing"))]
                write_sizes.push(bytes);
            }
        }
        Ok(Self {
            index,
            batch,
            body_bytes: if unsized_fts {
                text_limit()
            } else {
                body_bytes
            },
            unsized_fts,
            #[cfg(any(test, feature = "context-db-timing"))]
            write_sizes,
        })
    }
}

fn warm_rows(conn: &Connection, sql: &str, args: &[Value]) -> rusqlite::Result<()> {
    debug_assert!(conn.is_autocommit());
    let bind = args
        .iter()
        .map(|arg| match arg {
            Value::Null => Ok(ValueRef::Null),
            Value::Number(n) => n
                .as_i64()
                .map(ValueRef::Integer)
                .ok_or(rusqlite::Error::InvalidQuery),
            Value::String(s) => Ok(ValueRef::Text(s.as_bytes())),
            _ => Err(rusqlite::Error::InvalidQuery),
        })
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut statement = conn.prepare_cached(sql)?;
    let columns = statement.column_count();
    let bind = bind.into_iter().map(ToSqlOutput::Borrowed);
    let mut rows = statement.query(params_from_iter(bind))?;
    while let Some(row) = rows.next()? {
        // Read the payload as well as the keys, including any overflow pages.
        for column in 0..columns {
            row.get_ref(column)?;
        }
    }
    Ok(())
}

fn search_phase(phase: &str) -> bool {
    // Generic owner-only updates on a shared search key can miss a rowid
    // replaced by the indexer, without changing any shared search content.
    [
        "renumber/message_history_fts",
        "renumber/message_history_source",
        "renumber/message_fts_rowid_map",
        "renumber/message_index_skip",
    ]
    .iter()
    .any(|prefix| {
        phase == *prefix
            || phase
                .strip_prefix(prefix)
                .is_some_and(|tail| tail.starts_with('/'))
    })
}

fn read_batch(conn: &Connection, key: &str, index: usize) -> Result<Batch, String> {
    let body: String = conn
        .query_row(
            "SELECT value FROM schema_migrations_meta WHERE key=?1",
            params![batch_key(key, index)],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    serde_json::from_str(&body).map_err(|e| e.to_string())
}

/// Time only the transaction, not a bulk writer's subsequent PASSIVE checkpoint.
/// Bulk stages own checkpointing between batches, rather than transferring their
/// WAL backlog to a host's automatic checkpoint on its next commit. The final
/// marker telling the standalone plugin the session has moved, and other
/// standalone writes, retain their automatic checkpoint policy.
pub(crate) fn transaction<T>(
    conn: &mut Connection,
    phase: &str,
    write: impl FnOnce(&Connection) -> Result<T, String>,
) -> Result<T, String> {
    transaction_measured(conn, phase, write).map(|(value, _)| value)
}

pub(crate) fn transaction_measured<T>(
    conn: &mut Connection,
    phase: &str,
    write: impl FnOnce(&Connection) -> Result<T, String>,
) -> Result<(T, std::time::Duration), String> {
    let lock = crate::harness_switch::timing::start(crate::harness_switch::timing::Part::Lock);
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    drop(lock);
    let started = std::time::Instant::now();
    #[cfg(any(test, feature = "context-db-timing"))]
    let search_clock = if phase == FTS_PHASE {
        crate::search_write_timing::Clock::start()
    } else {
        None
    };
    #[cfg(feature = "context-db-timing")]
    let changes = tx.total_changes();
    #[cfg(test)]
    let measure = crate::move_in::tests::Measure::new(phase);
    let result = match write(&tx) {
        Ok(value) => tx.commit().map(|()| value).map_err(|e| e.to_string()),
        Err(error) => {
            tx.rollback().map_err(|e| e.to_string())?;
            Err(error)
        }
    };
    let held = started.elapsed();
    crate::harness_switch::timing::wrote(phase, held);
    #[cfg(any(test, feature = "context-db-timing"))]
    if let Some(clock) = search_clock.filter(|_| result.is_ok()) {
        clock.stop().save_replay(FTS_PHASE);
    }
    #[cfg(test)]
    drop(measure);
    #[cfg(test)]
    crate::move_in::tests::transaction_sample(conn, phase, held, result.is_ok());
    #[cfg(feature = "context-db-timing")]
    crate::context_db::timing::transaction(phase, conn.total_changes() - changes, held);
    let result = result?;
    #[cfg(test)]
    crate::move_in::tests::after_commit(phase)?;
    #[cfg(test)]
    crate::agent_data::crash::after_commit(phase)?;
    let _ = phase;
    Ok((result, held))
}
