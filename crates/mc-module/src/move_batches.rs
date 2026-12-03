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
use std::cell::RefCell;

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

const BATCH_WRITES: usize = 32;
const DISCOVERY_ROWS: usize = 512;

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

/// Completed backfills provide an indexed session -> FTS rowid lookup. Older
/// stores may contain unmapped rows: walk bounded rowid pages in autocommit
/// mode, releasing each read snapshot before reading the next page. Old
/// stores also hold index rows with no chat id or no message id: a row with
/// no chat id is no chat's and is passed over, and one with no message id is
/// returned with an empty one, so neither stops a delete half way.
pub(crate) fn message_rows(
    conn: &Connection,
    session: &str,
) -> rusqlite::Result<Vec<(i64, String)>> {
    // Deleting or counting these rows does not need the message position.
    // Columns in the full-text index are untyped and can hold non-integers.
    Ok(discover_message_rows(conn, session, false)?
        .0
        .into_iter()
        .map(|row| (row.id, row.mid))
        .collect())
}

pub(crate) fn message_rows_with_positions(
    conn: &Connection,
    session: &str,
) -> rusqlite::Result<Vec<SearchRow>> {
    discover_message_rows(conn, session, true).map(|(rows, _)| rows)
}

/// Rowids of the chat's search rows and of unowned rows encountered by the
/// legacy walk. The retire reports the latter once across its whole round.
pub(crate) fn message_rowids_for_retire(
    conn: &Connection,
    session: &str,
) -> rusqlite::Result<(Vec<i64>, Vec<i64>)> {
    let (rows, unowned) = discover_message_rows(conn, session, false)?;
    Ok((rows.into_iter().map(|row| row.id).collect(), unowned))
}

fn discover_message_rows(
    conn: &Connection,
    session: &str,
    with_positions: bool,
) -> rusqlite::Result<(Vec<SearchRow>, Vec<i64>)> {
    let mapped = conn
        .query_row(
            "SELECT completed FROM message_fts_rowid_map_backfill_state WHERE id=1",
            [],
            |r| r.get::<_, bool>(0),
        )
        .optional()?
        .unwrap_or(false);
    if mapped {
        let ordinal = if with_positions {
            "f.message_ordinal"
        } else {
            "0"
        };
        let mut found = Vec::new();
        let mut cursor = i64::MIN;
        let mut relation = ">=";
        loop {
            let rows: Vec<SearchRow> = conn
                .prepare(&format!(
                    "SELECT f.rowid, f.message_id, {ordinal} FROM message_fts_rowid_map m
                JOIN message_history_fts f ON f.rowid=m.fts_rowid
                WHERE m.session_id=?1 AND f.session_id=?1 AND m.fts_rowid {relation} ?2
                ORDER BY m.fts_rowid LIMIT {DISCOVERY_ROWS}"
                ))?
                .query_map(params![session, cursor], SearchRow::read)?
                .collect::<Result<_, _>>()?;
            if rows.is_empty() {
                break;
            }
            cursor = rows.last().unwrap().id;
            relation = ">";
            found.extend(rows);
        }
        return Ok((found, Vec::new()));
    }
    let mut found = Vec::new();
    let mut unowned = Vec::new();
    let mut cursor = i64::MIN;
    let mut relation = ">=";
    let ordinal = if with_positions {
        "message_ordinal"
    } else {
        "0"
    };
    loop {
        let mut statement = conn.prepare(&format!(
            "SELECT rowid, message_id, {ordinal}, session_id FROM message_history_fts WHERE rowid {relation} ?1 ORDER BY rowid LIMIT {DISCOVERY_ROWS}"))?;
        let mut page = statement.query([cursor])?;
        let mut advanced = false;
        while let Some(row) = page.next()? {
            advanced = true;
            cursor = row.get(0)?;
            match row.get_ref(3)?.as_str() {
                Ok(owner) if owner == session => found.push(SearchRow {
                    id: cursor,
                    mid: row.get_ref(1)?.as_str().unwrap_or_default().to_owned(),
                    ordinal: row.get::<_, Option<_>>(2)?.unwrap_or_default(),
                }),
                Ok(_) => (),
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

pub(crate) struct SearchRow {
    pub(crate) id: i64,
    pub(crate) mid: String,
    pub(crate) ordinal: i64,
}

impl SearchRow {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            mid: row.get::<_, Option<_>>(1)?.unwrap_or_default(),
            ordinal: row.get::<_, Option<_>>(2)?.unwrap_or_default(),
        })
    }
}

/// Include rows displaced from the rowid map by an index replacement.
pub(crate) fn all_message_rows(
    conn: &Connection,
    session: &str,
) -> rusqlite::Result<Vec<SearchRow>> {
    conn.prepare(
        "SELECT rowid, message_id, message_ordinal FROM message_history_fts WHERE session_id=?1 ORDER BY rowid",
    )?
    .query_map([session], SearchRow::read)?
    .collect()
}

pub(crate) fn search_source_rows(
    conn: &Connection,
    harness: &str,
    session: &str,
) -> rusqlite::Result<Vec<SearchRow>> {
    conn.prepare("SELECT rowid, message_id, message_ordinal FROM message_history_source WHERE session_id = ?1 AND harness = ?2")?
        .query_map(params![session, harness], SearchRow::read)?.collect()
}

pub(crate) const SEARCH_SKIP_ROWS: &str = "SELECT key,value FROM schema_migrations_meta
    WHERE key>=?1 AND key<?2 ORDER BY key";
pub(crate) const SEARCH_SKIP_PREFIX: &str = "message_index_skip:";

pub(crate) fn search_skip_bounds(session: &str) -> (String, String) {
    let prefix = format!("{SEARCH_SKIP_PREFIX}[{}", serde_json::json!(session));
    // The comma terminates the first array member. Its byte successor gives
    // the exclusive end of the range regardless of the session's contents.
    (format!("{prefix},"), format!("{prefix}-"))
}

pub(crate) fn session_tables(conn: &Connection) -> Result<Vec<String>, String> {
    conn.prepare(
        "SELECT m.name FROM sqlite_master m WHERE m.type='table'
        AND EXISTS(SELECT 1 FROM pragma_table_info(m.name) WHERE name='session_id')
        AND EXISTS(SELECT 1 FROM pragma_table_info(m.name) WHERE name='harness') ORDER BY m.name",
    )
    .and_then(|mut s| s.query_map([], |r| r.get(0))?.collect())
    .map_err(|e| e.to_string())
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
    moved_times: RefCell<std::collections::BTreeMap<i64, u64>>,
    stretch_coordinates: RefCell<std::collections::BTreeMap<i64, StretchCoordinates>>,
    /// The chat ids the plan moves rows out of or into.
    guarded: RefCell<Vec<String>>,
}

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
fn guard_check(tx: &Connection, guarded: &[String]) -> Result<(), String> {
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
        if batches
            .last()
            .is_none_or(|batch| batch.phase != *phase || batch.writes.len() == BATCH_WRITES)
        {
            batches.push(Batch {
                phase: phase.clone(),
                writes: Vec::new(),
            });
        }
        batches.last_mut().unwrap().writes.push(Write {
            sql: sql.into(),
            args,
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
        if activate.is_some() {
            let token: String = conn
                .query_row("SELECT hex(randomblob(16))", [], |row| row.get(0))
                .map_err(|error| error.to_string())?;
            record["stage_token"] = token.into();
        }
        // A corrected list may need fewer batches than an interrupted stage.
        // Its old suffix must not survive the new plan's completion.
        let obsolete = if crate::move_batches::record(conn, key)?
            .is_some_and(|prior| prior["state"] == "staging")
        {
            let first = batch_key(key, 0);
            let prefix = &first[..first.len() - 8];
            let mut statement = conn.prepare("SELECT key FROM schema_migrations_meta WHERE substr(key,1,length(?1))=?1 ORDER BY key").map_err(|e| e.to_string())?;
            let old = statement
                .query_map([prefix], |row| row.get::<_, String>(0))
                .map_err(|e| e.to_string())?;
            old.collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?
                .into_iter()
                .filter(|key| {
                    key[prefix.len()..]
                        .parse::<usize>()
                        .is_ok_and(|index| index >= total)
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        // An incomplete staging pass has changed no session rows and can be
        // rebuilt. Publish 'applying' only after every batch is durable.
        let mut writer = checkpoints::Writer::new(conn)?;
        writer.transaction("stage/start", |tx| {
            if activate.is_some() {
                check_retire_ids(tx, &guarded)?;
                if crate::move_batches::record(tx, key)?.is_some() {
                    return Err("move_plan_changed: another mover is using this plan key".into());
                }
            } else {
                guard_check(tx, &guarded)?;
                if retire_bookkeeping() {
                    crate::retire::rows::name_plan(tx, &guarded, key).map_err(|e| e.to_string())?;
                }
                // A new plan has no old names to release. Only look up the
                // previous record when the key is already in use.
                let inserted = tx.execute(
                    "INSERT INTO schema_migrations_meta(key,value) VALUES (?1,?2) ON CONFLICT(key) DO NOTHING",
                    params![key, record.to_string()],
                ).map_err(|error| error.to_string())?;
                if inserted > 0 {
                    return Ok(());
                }
                if let Some(prior) = crate::move_batches::record(tx, key)? {
                    // A replacement may name fewer chats than the old plan.
                    // Release the names that the replacement won't carry.
                    let current = guarded_of(&record);
                    let mut removed = guarded_of(&prior);
                    removed.retain(|id| !current.contains(id));
                    release_progress_names(tx, key, &removed)?;
                }
            }
            save(tx, key, &record)
        })?;
        for key in obsolete {
            writer.transaction("stage/discard", |tx| {
                tx.execute("DELETE FROM schema_migrations_meta WHERE key=?1", [key])
                    .map_err(|e| e.to_string())?;
                Ok(())
            })?;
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
                if activate.is_some() {
                    hash_frame(&mut checksum, body.as_bytes());
                }
                pending.push_back((index, body));
            }
            let result = writer.grouped("stage/batch", |tx| {
                if activate.is_some() {
                    // This scratch can include chat text even though the
                    // move has not started. A retire can still win here.
                    check_retire_ids(tx, &guarded)?;
                    if crate::move_batches::record(tx, key)?.as_ref() != Some(&record) {
                        return Err(
                            "move_plan_changed: another mover replaced this staged plan".into()
                        );
                    }
                }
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
                Ok(count)
            });
            match result {
                Ok(count) => staged += count,
                Err(error) => {
                    if activate.is_some() && error.starts_with("session_retired:") {
                        drop(writer);
                        discard_retired_staging(conn, key, &record)?;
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
        if activate.is_some() {
            if let Some(hook) = BEFORE_MOVE_START.with_borrow_mut(Option::take) {
                hook();
            }
        }
        let activated = writer.transaction("stage/ready", |tx| {
            if let Some(activate) = activate {
                guard_check(tx, &guarded)?;
                if crate::move_batches::record(tx, key)?.as_ref() != Some(&staged_record)
                    || staged_checksum(tx, key, total)? != expected
                {
                    return Err(
                        "move_plan_changed: the staged plan does not match this request".into(),
                    );
                }
                activate(tx)?;
                // Retire deletes by chat id. Publish both names with the
                // moving fences so neither chat can be deleted mid-move.
                if retire_bookkeeping() {
                    crate::retire::rows::name_plan(tx, &guarded, key).map_err(|e| e.to_string())?;
                }
            }
            save(tx, key, &record)
        });
        if let Err(error) = activated {
            drop(writer);
            if activate.is_some() {
                if error.starts_with("session_retired:") {
                    discard_retired_staging(conn, key, &staged_record)?;
                } else {
                    discard_staging(conn, key, Some(&staged_record))?;
                }
            }
            return Err(error);
        }
        writer.finish()?;
        drop(writer);
        replay(conn, key, activate.is_none())?;
        Ok(())
    }
}

fn discard_retired_staging(conn: &mut Connection, key: &str, record: &Value) -> Result<(), String> {
    let before: i64 = conn
        .pragma_query_value(None, "secure_delete", |row| row.get(0))
        .map_err(|error| error.to_string())?;
    conn.pragma_update(None, "secure_delete", 1)
        .map_err(|error| error.to_string())?;
    let discarded = discard_staging(conn, key, Some(record));
    let restored = conn
        .pragma_update(None, "secure_delete", before)
        .map_err(|error| error.to_string());
    discarded.map(|_| ()).and(restored)
}

type Activate<'a> = dyn Fn(&Connection) -> Result<(), String> + 'a;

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
    let Some(prior) = record(conn, key)?.filter(|prior| prior["state"] == "staging") else {
        return Ok(0);
    };
    if expected.is_some_and(|expected| expected != &prior) {
        return Ok(0);
    }
    let (start, end) = batch_bounds(key);
    let mut total = 0;
    loop {
        let (more, removed) = transaction(conn, "stage/discard", |tx| {
            if record(tx, key)?.as_ref() != Some(&prior) {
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

pub(crate) const BATCH_PREFIX: &str = "mode3_batch:";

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

pub(crate) fn record(conn: &Connection, key: &str) -> Result<Option<Value>, String> {
    conn.query_row(
        "SELECT value FROM schema_migrations_meta WHERE key=?1",
        params![key],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(|e| e.to_string())?
    .map(|text| {
        serde_json::from_str(&text).map_err(|e| format!("move_progress_invalid: {key}: {e}"))
    })
    .transpose()
}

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
    let mut pending = std::collections::VecDeque::<(usize, Batch)>::new();
    let mut loaded = next;
    while next < total {
        if pending.is_empty() {
            pending.push_back((loaded, read_batch(&writer, key, loaded)?));
            loaded += 1;
        }
        let phase = pending.front().unwrap().1.phase.clone();
        let limit = writer.limit(&phase);
        while loaded < total && pending.len() < limit && pending.back().unwrap().1.phase == phase {
            pending.push_back((loaded, read_batch(&writer, key, loaded)?));
            loaded += 1;
        }
        let expected = progress.clone();
        let completed = writer.grouped(&phase, |tx| {
            if record(tx, key)?.as_ref() != Some(&expected) {
                return Err("move_in_progress: another mover advanced the session; retry".into());
            }
            if check_retire_during_replay {
                guard_check(tx, &guarded)?;
            }
            let started = std::time::Instant::now();
            let mut count = 0;
            while count < limit
                && pending
                    .front()
                    .is_some_and(|(_, batch)| batch.phase == phase)
                && (count == 0 || write_window_open(started))
            {
                let (index, batch) = pending.pop_front().unwrap();
                for mut write in batch.writes {
                    if write.sql == REKEY_SCORES {
                        let late = scores::rekey(tx, &write.args)?;
                        if late > 0 {
                            progress["carried_score_selections"] = late.into();
                        }
                        continue;
                    }
                    if fts::is_ordinal_update(&write.sql) {
                        write.sql = fts::replay_ordinal_update(&write.sql, ordinal_update).into();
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
        next += completed;
    }
    progress["state"] = "done".into();
    writer.transaction("finish", |tx| {
        if check_retire_during_replay && retire_bookkeeping() {
            crate::retire::rows::unname_plan(tx, &guarded, key).map_err(|e| e.to_string())?;
            crate::retire::rows::bump_plan_epoch(tx).map_err(|e| e.to_string())?;
        }
        save(tx, key, &progress)
    })?;
    writer.finish()?;
    Ok(true)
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

fn transaction_measured<T>(
    conn: &mut Connection,
    phase: &str,
    write: impl FnOnce(&Connection) -> Result<T, String>,
) -> Result<(T, std::time::Duration), String> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let started = std::time::Instant::now();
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
    #[cfg(test)]
    drop(measure);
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
