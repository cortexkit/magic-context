//! Deleting one session's rows from `context.db` in bounded batches.
//!
//! A long head has several hundred thousand rows, and other sessions write
//! the same store meanwhile. So nothing is deleted in one transaction: each
//! table's rows are found first, without the write lock, then deleted a
//! group at a time by the offline mover's writer
//! ([`crate::move_batches::Writer`]), which ends each write transaction
//! after the mover's window (about 20 ms) and leaves the lock free for at
//! least as long before taking it again. The full-text index is found
//! through its rowid map a page at a time, never by a scan of the index.
//!
//! Every step can run again: each delete names a row by its rowid and
//! checks again that the row is the session's, so a deletion cut off at any
//! batch is finished by running it again from the top.

use std::time::{Duration, Instant};

use rusqlite::{params_from_iter, Connection, OptionalExtension};

use super::tables::{Scope, DELETED};
use crate::move_batches::{harness_rows, message_rows, quoted, write_window_open, Writer};

/// What one session's deletion removed from `context.db`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Removed {
    /// Rows deleted, across every table.
    pub rows: u64,
    /// Chat excerpts cleared from kept classification rows.
    pub excerpts: u64,
    /// Other sessions' second-turn records whose copies of this session's
    /// text were cleared ([`super::scrub`]).
    pub scrubbed: u64,
    /// Tables keyed by the session id alone that were left alone, because
    /// another harness holds rows under the same session id.
    pub shared_skipped: usize,
    /// How many write transactions it took, and the longest one.
    pub transactions: usize,
    pub longest: Duration,
    /// The table whose write transaction was the longest.
    pub longest_phase: String,
}

impl Removed {
    fn held(&mut self, phase: &str, held: Duration) {
        #[cfg(test)]
        if held > Duration::from_millis(20) {
            eprintln!("retire: a {phase} transaction held the lock {held:?}");
        }
        self.transactions += 1;
        if held > self.longest {
            self.longest = held;
            self.longest_phase = phase.to_owned();
        }
    }
}

/// One kind of row write a step makes, on parameters `?1` (the row's rowid),
/// `?2` (session id) and, when `harness` is set, `?3` (harness).
struct Step {
    table: String,
    scope: Scope,
    /// The table has a harness column.
    harness: bool,
    /// The table has no rowid (`WITHOUT ROWID`); its rows are deleted by
    /// their key, a bounded chunk at a time.
    keyed: bool,
}

/// Delete every row of the session (`harness`, `session`) that
/// [`super::tables`] says goes, and clear the chat excerpts of the rows it
/// keeps. Tables with a `session_id` column that the list does not name are
/// deleted too, first, by the session (and harness, when they have one).
pub(crate) fn delete_session(
    conn: &mut Connection,
    harness: &str,
    session: &str,
) -> Result<Removed, String> {
    // An empty id is what observations copied from another computer carry;
    // it never names a session of this one.
    if session.is_empty() || harness.is_empty() {
        return Err("refusing to delete rows of an empty session id or harness".into());
    }
    let steps = steps(conn)?;
    let shared = shared_session_id(conn, harness, session)?;
    let mut removed = Removed::default();
    if !shared {
        // Save which facts and items are the session's before any of them
        // goes, so the copies can be found after (see `super::scrub`).
        let material = super::scrub::collect(conn, harness, session)
            .map_err(|error| format!("collecting the session's facts: {error}"))?;
        if !material.is_empty() {
            super::scrub::save(conn, harness, session, &material)
                .map_err(|error| format!("saving the session's fact ids: {error}"))?;
        }
    }
    for step in steps {
        let needs_unique_id = !matches!(step.scope, Scope::Harness(_));
        if shared && needs_unique_id {
            removed.shared_skipped += 1;
            continue;
        }
        if step.scope == Scope::Publication {
            // The session's kept classification rows lose their excerpt
            // before the publications go; neither depends on the other.
            clear_excerpts(conn, session, &mut removed)?;
        }
        if step.keyed {
            if !matches!(step.scope, Scope::Harness(_) | Scope::Session) {
                return Err(format!(
                    "{} has no rowids and is not keyed by the session",
                    step.table
                ));
            }
            apply_keyed(conn, &step, harness, session, &mut removed)?;
            continue;
        }
        let rows = discover(conn, &step, harness, session)?;
        apply(conn, &step, &rows, harness, session, &mut removed)?;
    }
    if !shared {
        // Only now, with the facts gone and the excerpts cleared: a stage
        // that closed before this point is found here, and one that closes
        // later finds its material gone in its own closing transaction.
        let material = super::scrub::saved(conn, harness, session)
            .map_err(|error| format!("reading the session's fact ids: {error}"))?;
        if let Some(material) = material {
            let (stages, checks) = super::scrub::closed(conn, session, harness, &material)
                .map_err(|error| format!("finding second-turn copies: {error}"))?;
            let stages = batched(conn, "retire/stages", &stages, &mut removed, |tx, rowid| {
                super::scrub::scrub_stage(tx, rowid)
                    .map(|n| n as u64)
                    .map_err(|e| e.to_string())
            })?;
            let checks = batched(conn, "retire/checks", &checks, &mut removed, |tx, rowid| {
                super::scrub::scrub_check(tx, rowid)
                    .map(|n| n as u64)
                    .map_err(|e| e.to_string())
            })?;
            removed.scrubbed += stages + checks;
            super::scrub::forget(conn, harness, session)
                .map_err(|error| format!("forgetting the session's fact ids: {error}"))?;
        }
    }
    Ok(removed)
}

/// The deletion steps, in order: tables the list does not name first, then
/// [`DELETED`] as far as the schema has each table.
fn steps(conn: &Connection) -> Result<Vec<Step>, String> {
    let tables: Vec<(String, bool, bool, bool)> = conn
        .prepare(
            "SELECT m.name,
                    EXISTS(SELECT 1 FROM pragma_table_info(m.name) WHERE name = 'session_id'),
                    EXISTS(SELECT 1 FROM pragma_table_info(m.name) WHERE name = 'harness'),
                    upper(m.sql) LIKE '%WITHOUT ROWID%'
               FROM sqlite_master m WHERE m.type = 'table' ORDER BY m.name",
        )
        .and_then(|mut statement| {
            statement
                .query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })?
                .collect()
        })
        .map_err(|error| error.to_string())?;
    let mut steps = Vec::new();
    for (name, has_session, has_harness, keyed) in &tables {
        let named = DELETED.iter().any(|table| table.name == name)
            || super::tables::KEPT.iter().any(|table| table.name == name);
        if *has_session && !named {
            steps.push(Step {
                table: name.clone(),
                scope: if *has_harness {
                    Scope::Harness("")
                } else {
                    Scope::Session
                },
                harness: *has_harness,
                keyed: *keyed,
            });
        }
    }
    for table in DELETED {
        if let Some((_, _, has_harness, keyed)) =
            tables.iter().find(|(name, ..)| name == table.name)
        {
            steps.push(Step {
                table: table.name.to_owned(),
                scope: table.scope,
                harness: *has_harness && matches!(table.scope, Scope::Harness(_)),
                keyed: *keyed,
            });
        }
    }
    Ok(steps)
}

/// Whether another harness holds rows under the same session id. Rows of
/// tables that have no harness column can't be told apart then, so they
/// are left alone. Only the tables indexed by session id are asked.
fn shared_session_id(conn: &Connection, harness: &str, session: &str) -> Result<bool, String> {
    for table in DELETED
        .iter()
        .filter(|table| matches!(table.scope, Scope::Harness(_)))
    {
        if !indexed_by_session(conn, table.name)? {
            continue;
        }
        let found: bool = conn
            .query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM {} WHERE session_id = ?1 AND harness <> ?2)",
                    quoted(table.name)
                ),
                [session, harness],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        if found {
            return Ok(true);
        }
    }
    Ok(false)
}

fn indexed_by_session(conn: &Connection, table: &str) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_index_list(?1) l
            JOIN pragma_index_info(l.name) i WHERE i.seqno = 0 AND i.name = 'session_id' AND l.partial = 0)",
        [table],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

const PUBLICATIONS: &str =
    "SELECT publication_id FROM memory_publications WHERE source_session_id = ?1";

/// The rowids of the session's rows of the step's table, read without the
/// write lock.
fn discover(
    conn: &Connection,
    step: &Step,
    harness: &str,
    session: &str,
) -> Result<Vec<i64>, String> {
    let rowids = |sql: &str| -> Result<Vec<i64>, String> {
        conn.prepare(sql)
            .and_then(|mut statement| statement.query_map([session], |row| row.get(0))?.collect())
            .map_err(|error| error.to_string())
    };
    let table = quoted(&step.table);
    match step.scope {
        Scope::Harness(_) if step.harness => Ok(harness_rows(conn, &step.table, session)?
            .into_iter()
            .filter(|(_, owner)| owner == harness)
            .map(|(rowid, _)| rowid)
            .collect()),
        Scope::Harness(_) | Scope::Session => session_rows(conn, &step.table, session),
        Scope::MessageText => Ok(message_rows(conn, session)
            .map_err(|error| error.to_string())?
            .into_iter()
            .map(|(rowid, _)| rowid)
            .collect()),
        Scope::Publication | Scope::SourceSession => rowids(&format!(
            "SELECT rowid FROM {table} WHERE source_session_id = ?1 ORDER BY rowid"
        )),
        Scope::OfPublication => rowids(&format!(
            "SELECT rowid FROM {table} WHERE publication_id IN ({PUBLICATIONS}) ORDER BY rowid"
        )),
        Scope::FactLink => rowids(&format!("SELECT rowid FROM {table} WHERE {}", FACT_LINK)),
    }
}

/// The rowids of a table's rows of the session, for a table without a
/// harness column: through an index on `session_id` when there is one, else
/// by bounded rowid pages, as [`harness_rows`] does for the others.
fn session_rows(conn: &Connection, table: &str, session: &str) -> Result<Vec<i64>, String> {
    let quoted_table = quoted(table);
    if indexed_by_session(conn, table)? {
        return conn
            .prepare(&format!(
                "SELECT rowid FROM {quoted_table} WHERE session_id = ?1 ORDER BY rowid"
            ))
            .and_then(|mut statement| statement.query_map([session], |row| row.get(0))?.collect())
            .map_err(|error| error.to_string());
    }
    let mut found = Vec::new();
    let mut cursor = i64::MIN;
    loop {
        let rows: Vec<(i64, Option<String>)> = conn
            .prepare(&format!(
                "SELECT rowid, session_id FROM {quoted_table} WHERE rowid > ?1 ORDER BY rowid LIMIT 512"
            ))
            .and_then(|mut statement| {
                statement
                    .query_map([cursor], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect()
            })
            .map_err(|error| error.to_string())?;
        let Some(last) = rows.last() else { break };
        cursor = last.0;
        found.extend(
            rows.into_iter()
                .filter(|(_, owner)| owner.as_deref() == Some(session))
                .map(|(rowid, _)| rowid),
        );
    }
    Ok(found)
}

const FACT_LINK: &str = "fact_id IN (SELECT id FROM memory_pending_facts WHERE publication_id IN (SELECT publication_id FROM memory_publications WHERE source_session_id = ?1))
     OR block_id IN (SELECT id FROM memory_fact_blocks WHERE publication_id IN (SELECT publication_id FROM memory_publications WHERE source_session_id = ?1))";

/// The statements that delete one row, checking again that it is the
/// session's: `?1` is its rowid, `?2` the session id, `?3` the harness.
fn statements(step: &Step) -> Vec<String> {
    let table = quoted(&step.table);
    let session_check = |extra: &str| {
        let harness = if step.harness {
            " AND harness = ?3"
        } else {
            ""
        };
        let extra = if extra.is_empty() {
            String::new()
        } else {
            format!(" AND ({extra})")
        };
        format!("DELETE FROM {table} WHERE rowid = ?1 AND session_id = ?2{harness}{extra}")
    };
    match step.scope {
        Scope::Harness(extra) => vec![session_check(extra)],
        Scope::Session => vec![session_check("")],
        // The full-text row and its map row go together.
        Scope::MessageText => vec![
            "DELETE FROM message_history_fts WHERE rowid = ?1 AND session_id = ?2".into(),
            "DELETE FROM message_fts_rowid_map WHERE fts_rowid = ?1 AND session_id = ?2".into(),
        ],
        Scope::Publication | Scope::SourceSession => vec![format!(
            "DELETE FROM {table} WHERE rowid = ?1 AND source_session_id = ?2"
        )],
        Scope::OfPublication => vec![format!(
            "DELETE FROM {table} WHERE rowid = ?1 AND publication_id IN ({})",
            PUBLICATIONS.replace("?1", "?2")
        )],
        Scope::FactLink => vec![format!(
            "DELETE FROM {table} WHERE rowid = ?1 AND ({})",
            FACT_LINK.replace("?1", "?2")
        )],
    }
}

fn apply(
    conn: &mut Connection,
    step: &Step,
    rows: &[i64],
    harness: &str,
    session: &str,
    removed: &mut Removed,
) -> Result<(), String> {
    let statements = statements(step);
    let phase = format!("retire/{}", step.table);
    let deleted = batched(conn, &phase, rows, removed, |tx, rowid| {
        let mut deleted = 0;
        for sql in &statements {
            let mut statement = tx.prepare_cached(sql).map_err(|e| e.to_string())?;
            let changed = if step.harness {
                statement.execute(params_from_iter([
                    &rowid as &dyn rusqlite::ToSql,
                    &session,
                    &harness,
                ]))
            } else {
                statement.execute(params_from_iter([&rowid as &dyn rusqlite::ToSql, &session]))
            }
            .map_err(|e| format!("{}: {e}", step.table))?;
            deleted += changed as u64;
        }
        Ok(deleted)
    })?;
    removed.rows += deleted;
    Ok(())
}

/// How many rows one statement of [`apply_keyed`] deletes at most.
const KEYED_CHUNK: usize = 256;

/// Delete the session's rows of a table without rowids, a chunk of at most
/// [`KEYED_CHUNK`] rows per statement, in the mover's bounded write
/// transactions, until none is left. Such tables hold small per-session
/// state, and their key always starts with the session.
fn apply_keyed(
    conn: &mut Connection,
    step: &Step,
    harness: &str,
    session: &str,
    removed: &mut Removed,
) -> Result<(), String> {
    let key: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info(?1) WHERE pk > 0 ORDER BY pk")
        .and_then(|mut statement| {
            statement
                .query_map([&step.table], |row| row.get(0))?
                .collect()
        })
        .map_err(|error| error.to_string())?;
    let key = key
        .iter()
        .map(|name| quoted(name))
        .collect::<Vec<_>>()
        .join(", ");
    let table = quoted(&step.table);
    let mut filter = "session_id = ?1".to_owned();
    if step.harness {
        filter.push_str(" AND harness = ?2");
    }
    if let Scope::Harness(extra) = step.scope {
        if !extra.is_empty() {
            filter.push_str(&format!(" AND ({extra})"));
        }
    }
    let sql = format!(
        "DELETE FROM {table} WHERE ({key}) IN (SELECT {key} FROM {table} WHERE {filter} LIMIT {KEYED_CHUNK})"
    );
    let phase = format!("retire/{}", step.table);
    let mut writer = Writer::new(conn)?;
    loop {
        let mut deleted = 0u64;
        let mut done = false;
        writer.grouped(&phase, |tx| {
            let started = Instant::now();
            let mut count = 0;
            while count == 0 || write_window_open(started) {
                let mut statement = tx.prepare_cached(&sql).map_err(|e| e.to_string())?;
                let changed = if step.harness {
                    statement.execute(rusqlite::params![session, harness])
                } else {
                    statement.execute(rusqlite::params![session])
                }
                .map_err(|e| format!("{}: {e}", step.table))?;
                deleted += changed as u64;
                count += 1;
                if changed < KEYED_CHUNK {
                    done = true;
                    break;
                }
            }
            Ok(count)
        })?;
        removed.rows += deleted;
        removed.held(&phase, writer.last_held());
        #[cfg(test)]
        interrupt::after_batch()?;
        if done {
            break;
        }
    }
    writer.finish()
}

/// Run `write` for each of `rows` in the mover's bounded write
/// transactions: each takes as many rows as fit its window, and the lock is
/// left free between them. Returns the sum of what `write` returned.
fn batched(
    conn: &mut Connection,
    phase: &str,
    rows: &[i64],
    removed: &mut Removed,
    write: impl Fn(&Connection, i64) -> Result<u64, String>,
) -> Result<u64, String> {
    if rows.is_empty() {
        return Ok(0);
    }
    let mut rows = rows.iter().copied();
    let mut pending = rows.next();
    let mut total = 0;
    let mut writer = Writer::new(conn)?;
    while pending.is_some() {
        let limit = writer.limit(phase);
        let mut changed = 0u64;
        writer.grouped(phase, |tx| {
            let started = Instant::now();
            let mut count = 0;
            while count < limit && (count == 0 || write_window_open(started)) {
                let Some(rowid) = pending else { break };
                changed += write(tx, rowid)?;
                pending = rows.next();
                count += 1;
            }
            Ok(count)
        })?;
        total += changed;
        removed.held(phase, writer.last_held());
        #[cfg(test)]
        interrupt::after_batch()?;
    }
    writer.finish()?;
    Ok(total)
}

/// Clear the chat excerpt of the session's classification rows, which stay
/// because they are about project memories.
fn clear_excerpts(
    conn: &mut Connection,
    session: &str,
    removed: &mut Removed,
) -> Result<(), String> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'memory_classification_items'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    if exists.is_none() {
        return Ok(());
    }
    let rows: Vec<i64> = conn
        .prepare(
            "SELECT rowid FROM memory_classification_items
              WHERE source_session_id = ?1 AND excerpt IS NOT NULL ORDER BY rowid",
        )
        .and_then(|mut statement| statement.query_map([session], |row| row.get(0))?.collect())
        .map_err(|error| error.to_string())?;
    let cleared = batched(conn, "retire/excerpts", &rows, removed, |tx, rowid| {
        tx.prepare_cached(
            "UPDATE memory_classification_items SET excerpt = NULL
              WHERE rowid = ?1 AND source_session_id = ?2",
        )
        .and_then(|mut statement| statement.execute(rusqlite::params![rowid, session]))
        .map(|changed| changed as u64)
        .map_err(|e| e.to_string())
    })?;
    removed.excerpts += cleared;
    Ok(())
}

/// A test stops a deletion after a number of committed batches, the way a
/// restart would cut it off.
#[cfg(test)]
pub(crate) mod interrupt {
    use std::cell::Cell;

    thread_local! {
        static AFTER: Cell<Option<usize>> = const { Cell::new(None) };
    }

    /// Stop the next deletion on this thread right after its `batches`-th
    /// commit from now (at least one).
    pub(crate) fn after(batches: usize) {
        AFTER.with(|after| after.set(Some(batches.max(1))));
    }

    /// Forget a stop that a delete with fewer batches never reached.
    pub(crate) fn clear() {
        AFTER.with(|after| after.set(None));
    }

    pub(super) fn after_batch() -> Result<(), String> {
        AFTER.with(|after| match after.get() {
            Some(1) => {
                after.set(None);
                Err("interrupted".into())
            }
            Some(left) => {
                after.set(Some(left - 1));
                Ok(())
            }
            None => Ok(()),
        })
    }
}
