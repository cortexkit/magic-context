//! Resumable conversion of legacy memory rows and tombstones into shared versions.

mod legacy;
mod proof;
#[cfg(test)]
mod tests;

use std::time::{Duration, Instant};

use mc_share::{store::Row, Content, Entropy, Rank, Version};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use sha2::{Digest, Sha256};

use crate::{
    context_db::{Change, ContextDb},
    context_migrations::{replica_schema as schema, shared_memories_127},
    replica_projection::{fact_of, settle_fact},
    schema_compat, shared_changes,
};
use shared_changes::{ProjectEligibility, BATCH_ROWS};

use super::records;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OldStream {
    pub last_seq: u64,
    pub gap: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Legacy,
    Converting,
    Done(OldStream),
}

pub fn stage(conn: &Connection) -> rusqlite::Result<Stage> {
    conn.prepare_cached("SELECT stage, last_seq, gap FROM shared_change_over WHERE singleton = 1")?
        .query_row([], |row| match row.get::<_, String>(0)?.as_str() {
            "converting" => Ok(Stage::Converting),
            "done" => Ok(Stage::Done(OldStream {
                last_seq: u64::from(row.get::<_, u32>(1)?),
                gap: row.get(2)?,
            })),
            _ => Err(rusqlite::Error::InvalidQuery),
        })
        .optional()
        .map(|stage| stage.unwrap_or(Stage::Legacy))
}

/// Keep the first startup that can participate in change-over. A new store writes zero
/// before its initialized file is made visible.
pub fn first_run(conn: &Connection, now_ms: i64) -> rusqlite::Result<i64> {
    const KEY: &str = "shared_memories_first_run";
    let read = || {
        conn.query_row(
            "SELECT value FROM context_store_meta WHERE key = ?1",
            [KEY],
            |row| {
                row.get::<_, String>(0)?
                    .parse::<i64>()
                    .ok()
                    .filter(|ms| *ms >= 0)
                    .ok_or(rusqlite::Error::InvalidQuery)
            },
        )
    };
    if let Some(first) = read().optional()? {
        return Ok(first);
    }
    conn.execute(
        "INSERT OR IGNORE INTO context_store_meta(key, value) VALUES (?1, ?2)",
        params![KEY, now_ms.to_string()],
    )?;
    read()
}

const VERSION_PHASE: i64 = 3;
const PROOF_START: i64 = 4;
const PROOF_IDS: i64 = 7;
const FACTS: i64 = 8;
const PROVED: i64 = 9;
// Leave room for SQLite to commit the work, including any WAL checkpoint.
const PAGE_WORK: Duration = Duration::from_millis(20);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Progress {
    /// The caller can certify the durable proof with `finish`.
    pub finished: bool,
    /// Time to give other writers before the next change-over transaction.
    pub pause: Duration,
}

#[cfg(test)]
thread_local! {
    static LAST_TRANSACTION: std::cell::Cell<std::time::Duration> = const { std::cell::Cell::new(std::time::Duration::ZERO) };
    static LAST_COMMIT: std::cell::Cell<std::time::Duration> = const { std::cell::Cell::new(std::time::Duration::ZERO) };
}

/// Stop legacy capture and commit the fence before any versions are built.
/// The caller must finish reading the sealed legacy stream, including queued
/// rereads. If a decryption key never arrives, it waits the full grace period
/// before calling this function and reports the missing messages as a gap.
/// Having read that stream, every edit still waiting is newer than what the
/// stream settled, so it takes a stamp of its own time.
pub fn begin(db: &ContextDb, old: OldStream) -> rusqlite::Result<()> {
    begin_from(db, old, 0)
}

/// Begin where the old stream could not be read to its end. A waiting edit
/// can then be older than an edit the stream settled, which carries no time.
/// Only edits made at or after `stamped_from` (Unix milliseconds) are known
/// to be newer and take a stamp. The others keep the order of their
/// revisions; `i64::MAX` leaves every one of them there.
pub fn begin_from(db: &ContextDb, old: OldStream, stamped_from: i64) -> rusqlite::Result<()> {
    write(db, |tx| {
        if started(tx)? {
            return Ok(());
        }
        let last = old
            .last_seq
            .checked_add(1)
            .and_then(|n| u32::try_from(n).ok());
        if last.is_none()
            || tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM replica_ids WHERE seq < 0 OR seq > 4294967295)
                 OR EXISTS(SELECT 1 FROM replica_passed WHERE seq < 0 OR seq > 4294967295)
                 OR EXISTS(SELECT 1 FROM replica_restore WHERE seq < 0 OR seq > 4294967295)",
                [],
                |row| row.get::<_, bool>(0),
            )?
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        schema::remove_capture(tx)?;
        shared_changes::install(tx)?;
        schema_compat::raise_needed(
            tx,
            schema_compat::CONTEXT,
            shared_memories_127::VERSION as u32,
        )?;
        tx.execute(
            "INSERT INTO shared_change_over
             SELECT 1, 'converting', ?1, ?2 OR EXISTS(SELECT 1 FROM replica_restore)
                 OR EXISTS(SELECT 1 FROM replica_rejects WHERE reason GLOB 'unread by ck-mc *: *'),
                 0, NULL, NULL, (SELECT max(id) FROM memories),
                 (SELECT max(id) FROM memory_observations), (SELECT max(id) FROM primers), NULL,
                 lower(hex(randomblob(16))), NULL, NULL",
            params![old.last_seq as i64, old.gap],
        )?;
        save_stamped_from(tx, stamped_from)
    })
}

/// Finish a conversion found in a backup by the order of the revisions. The
/// waiting edits may have been converted once before, after the backup was
/// made: a second stamp would beat everything built on the first.
pub fn stamp_none(db: &ContextDb) -> rusqlite::Result<()> {
    write(db, |tx| save_stamped_from(tx, i64::MAX))
}

const STAMPED_FROM: &str = "shared_memories_stamped_from";

fn save_stamped_from(tx: &Connection, from: i64) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO context_store_meta(key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![STAMPED_FROM, from.to_string()],
    )?;
    Ok(())
}

fn stamped_from(conn: &Connection) -> rusqlite::Result<i64> {
    conn.prepare_cached("SELECT CAST(value AS INTEGER) FROM context_store_meta WHERE key = ?1")?
        .query_row([STAMPED_FROM], |row| row.get(0))
        .optional()
        .map(Option::unwrap_or_default)
}

/// Report whether a store switched capture, even during legacy schema setup.
pub fn started(conn: &Connection) -> rusqlite::Result<bool> {
    // Every write asks this. SQLite answers it from the schema it holds in
    // memory, while a query of `sqlite_schema` reads the whole schema's pages.
    if !conn.table_exists(Some("main"), "shared_change_over")? {
        return Ok(false);
    }
    conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM shared_change_over)")?
        .query_row([], |row| row.get(0))
}

/// Legacy tables can be installed by migrations that predate change-over.
/// Do not touch the old engine's data once its replacement owns capture.
pub fn require_legacy(conn: &Connection) -> rusqlite::Result<()> {
    if started(conn)? {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(())
}

pub(super) fn converting(conn: &Connection) -> rusqlite::Result<bool> {
    conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM shared_change_over WHERE stage = 'converting')",
    )?
    .query_row([], |row| row.get(0))
}

/// Advance one bounded transaction. Wait `Progress::pause` outside SQLite
/// before calling again or finishing: a converter that reacquires the lock
/// immediately can starve other writers even with short transactions.
/// A project version stays private unless the callback passed to
/// `convert_with_policy` confirms the project belongs to this fleet.
pub fn convert(db: &ContextDb, limit: usize) -> rusqlite::Result<Progress> {
    convert_with_policy(db, limit, None)
}

pub fn convert_with_policy(
    db: &ContextDb,
    limit: usize,
    fleet: Option<&ProjectEligibility>,
) -> rusqlite::Result<Progress> {
    if limit == 0 {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let start = Instant::now();
    let mut changed = Vec::new();
    let finished = write(db, |tx| {
        let deadline = Instant::now() + PAGE_WORK;
        let limit = limit.min(BATCH_ROWS);
        let (phase, after, end, next_seq) = tx.query_row(
            "SELECT phase, global_after, global_end, last_seq + 1 FROM shared_change_over",
            [],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    u64::from(row.get::<_, u32>(3)?),
                ))
            },
        )?;
        if phase < VERSION_PHASE || (PROOF_START..PROOF_IDS).contains(&phase) {
            identify_page(tx, phase, limit, deadline)?;
            return Ok(false);
        }
        if phase == FACTS {
            return settle_facts(tx, limit, deadline, &mut changed);
        }
        if phase == PROVED {
            return Ok(true);
        }

        let rows = legacy::page(tx, after.as_deref(), end.as_deref(), limit)?;
        let (_, initial) = records::state_and_change(tx)?;
        let order = Order {
            next_seq,
            stamped_from: stamped_from(tx)?,
        };
        let mut counter = initial;
        let mut last = None;
        for row in &rows {
            if phase == VERSION_PHASE || !proof::covered_id(tx, row)? {
                if phase == PROOF_IDS {
                    tracing::warn!(
                        global_id = row.id,
                        "ck-mc: shared memories: converting a row found by the coverage check"
                    );
                }
                counter = convert_row(tx, row, order, counter, fleet, None)?;
            }
            last = Some(&row.id);
            if Instant::now() >= deadline {
                break;
            }
        }
        if let Some(last) = last {
            tx.execute("UPDATE shared_change_over SET global_after = ?1", [last])?;
        }
        if counter != initial {
            records::save_change(tx, counter)?;
        }
        if rows.is_empty() {
            if phase == VERSION_PHASE {
                proof::start(tx)?;
            } else {
                proof::covered(tx)?;
            }
        }
        Ok(false)
    })?;
    for change in changed {
        db.changed(change);
    }
    Ok(Progress {
        finished,
        pause: start.elapsed().max(Duration::from_millis(10)),
    })
}

// Every old link target needs its identity before any body is frozen. Treat
// id assignment and building versions as separate resumable walks.
fn identify_page(
    tx: &Transaction<'_>,
    phase: i64,
    limit: usize,
    deadline: Instant,
) -> rusqlite::Result<()> {
    let slot = if phase >= PROOF_START {
        phase - PROOF_START
    } else {
        phase
    };
    let (table, end) = match slot {
        0 => (schema::MEMORIES, "memory_end"),
        1 => (schema::OBSERVATIONS, "observation_end"),
        2 => (schema::PRIMERS, "primer_end"),
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    let (after, end): (Option<i64>, Option<i64>) = tx
        .prepare_cached(&format!(
            "SELECT local_after, {end} FROM shared_change_over"
        ))?
        .query_row([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    let start = if after.is_some() {
        "id > ?1"
    } else {
        "?1 IS NULL"
    };
    let locals = tx
        .prepare_cached(&format!(
            "SELECT id, global_id, EXISTS(SELECT 1 FROM replica_ids r WHERE r.global_id=t.global_id)
             FROM {} t WHERE {start} AND id <= ?2 ORDER BY id LIMIT ?3",
            table.name,
        ))?
        .query_map(params![after, end, limit as i64], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, bool>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut last = None;
    for (id, global, known) in locals {
        if !known {
            let global = match global {
                Some(global) => global,
                None => tx.prepare_cached(&format!(
                    "UPDATE {} SET global_id = 'r.' || lower(hex(randomblob(16))) WHERE id = ?1 RETURNING global_id",
                    table.name,
                ))?.query_row([id], |row| row.get(0))?,
            };
            tx.prepare_cached(
                "INSERT INTO replica_ids(kind, global_id, local_id) VALUES (?1, ?2, ?3)",
            )?
            .execute(params![table.kind, global, id])?;
        }
        last = Some(id);
        if Instant::now() >= deadline {
            break;
        }
    }
    if let Some(last) = last {
        tx.execute("UPDATE shared_change_over SET local_after = ?1", [last])?;
    } else {
        tx.execute("UPDATE shared_change_over SET phase = phase + 1, local_after = NULL, global_after = NULL,
            global_end = CASE WHEN phase + 1 IN (?1, ?2) THEN (SELECT max(global_id) FROM replica_ids) END",
            [VERSION_PHASE, PROOF_IDS])?;
    }
    Ok(())
}

/// Choose anew which copy of a fact is shown. The old stream preferred a copy
/// it had delivered; computers that only share versions take the lowest id.
/// Returns whether the walk over all hidden copies is complete.
fn settle_facts(
    tx: &Transaction<'_>,
    limit: usize,
    deadline: Instant,
    changed: &mut Vec<Change>,
) -> rusqlite::Result<bool> {
    let hidden = tx
        .prepare_cached(
            "SELECT local_id FROM replica_derived
              WHERE local_id > COALESCE((SELECT local_after FROM shared_change_over), -1)
              ORDER BY local_id LIMIT ?1",
        )?
        .query_map([limit as i64], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if hidden.is_empty() {
        proof::complete(tx)?;
        return Ok(true);
    }
    tx.execute("INSERT INTO replica_applying(applying) VALUES (1)", [])?;
    let mut last = None;
    for local in hidden {
        if let Some(fact) = fact_of(tx, local)? {
            if settle_fact(tx, &fact, true)? {
                changed.push(fact.change());
            }
        }
        last = Some(local);
        if Instant::now() >= deadline {
            break;
        }
    }
    tx.execute("DELETE FROM replica_applying", [])?;
    tx.execute("UPDATE shared_change_over SET local_after = ?1", [last])?;
    Ok(false)
}

/// Certify the committed coverage proof. `None` means the caller must keep
/// running `convert`, either to finish the first proof or to repeat it after
/// capture was interrupted.
pub fn finish(db: &ContextDb) -> rusqlite::Result<Option<OldStream>> {
    write(db, |tx| {
        let (done, phase, old) = tx.query_row(
            "SELECT stage = 'done', phase, last_seq, gap FROM shared_change_over",
            [],
            |row| {
                Ok((
                    row.get::<_, bool>(0)?,
                    row.get::<_, i64>(1)?,
                    OldStream {
                        last_seq: u64::from(row.get::<_, u32>(2)?),
                        gap: row.get(3)?,
                    },
                ))
            },
        )?;
        if done {
            return Ok(Some(old));
        }
        let capture = shared_changes::capture_matches(tx)?;
        if !capture {
            schema::remove_capture(tx)?;
            shared_changes::remove(tx)?;
            shared_changes::install(tx)?;
        }
        if phase < PROOF_START {
            return Ok(None);
        }
        if !capture || !proof::certified(tx)? {
            proof::start(tx)?;
            return Ok(None);
        }
        tx.execute("UPDATE shared_change_over SET stage = 'done'", [])?;
        tx.execute(
            "DELETE FROM context_store_meta WHERE key = ?1",
            [STAMPED_FROM],
        )?;
        Ok(Some(old))
    })
}

fn write<T>(
    db: &ContextDb,
    f: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    db.with_connection(|conn| {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        #[cfg(test)]
        let start = std::time::Instant::now();
        let result = f(&tx)?;
        #[cfg(test)]
        let committing = std::time::Instant::now();
        tx.commit()?;
        #[cfg(test)]
        {
            let end = std::time::Instant::now();
            LAST_TRANSACTION.set(end.duration_since(start));
            LAST_COMMIT.set(end.duration_since(committing));
        }
        Ok(result)
    })
}

fn entropy(conn: &Connection) -> rusqlite::Result<Entropy> {
    conn.prepare_cached("SELECT random(), random(), random()")?
        .query_row([], |r| {
            Ok(Entropy {
                actor: r.get::<_, i64>(0)? as u64,
                last: r.get::<_, i64>(1)? as u64,
                tie: r.get::<_, i64>(2)? as u64,
            })
        })
}

/// Use the legacy converter's rank rules for a row kept during restore.
/// Do not advance the completed backup's conversion cursor.
pub(super) fn convert_kept(
    tx: &Transaction<'_>,
    undo: &Connection,
    id: &str,
    next_seq: u64,
) -> rusqlite::Result<()> {
    let (_, initial) = records::state_and_change(tx)?;
    let (kind, local, deleted) = tx
        .prepare_cached(
            "SELECT kind, local_id, deleted_at IS NOT NULL FROM replica_ids WHERE global_id = ?1",
        )?
        .query_row([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    let row = legacy::Remembered::kept(id.to_owned(), kind, local, deleted);
    let order = Order {
        next_seq,
        // A store stopped while it changes over has read the old stream. One
        // that hasn't begun can hold edits older than what that stream settled
        // since, and one that is done keeps an outbox nobody waits for.
        stamped_from: match started(undo)?.then(|| stage(undo)).transpose()? {
            Some(Stage::Converting) => stamped_from(undo)?,
            _ => i64::MAX,
        },
    };
    let counter = convert_row(tx, &row, order, initial, None, Some(undo))?;
    if counter != initial {
        records::save_change(tx, counter)?;
    }
    Ok(())
}

fn digest(content: &Content) -> rusqlite::Result<u64> {
    let bytes = serde_jcs::to_vec(content)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    let hash = Sha256::digest(bytes);
    Ok(u64::from_be_bytes(hash[..8].try_into().expect("eight digest bytes")) >> 1)
}

/// How a waiting edit compares with what the old stream settled.
#[derive(Clone, Copy)]
struct Order {
    /// Follows every message of the old stream, or zero when its end is unknown.
    next_seq: u64,
    /// Edits from this time on (Unix milliseconds) take a stamp of their own.
    stamped_from: i64,
}

fn convert_row(
    tx: &Transaction<'_>,
    row: &legacy::Remembered,
    order: Order,
    counter: u64,
    fleet: Option<&ProjectEligibility>,
    undo: Option<&Connection>,
) -> rusqlite::Result<u64> {
    let source = undo.unwrap_or(tx);
    let undo_evidence = undo.and_then(|source| legacy::one(source, &row.id).ok());
    let evidence = if undo.is_some() {
        undo_evidence.as_ref()
    } else {
        Some(row)
    };
    let notes = shared_changes::read_notes(tx, &row.id)?;
    if notes.first().is_some_and(|note| note.change == "insert")
        && evidence.is_some_and(legacy::Remembered::unsettled_identity)
    {
        return Ok(counter);
    }
    let last = notes.last();
    let delete = row.deleted || notes.iter().any(|note| note.change == "delete");
    let location = last
        .map(|note| (note.kind.as_str(), note.local_id))
        .or_else(|| row.local.map(|local| (row.kind.as_str(), local)));
    let content = if delete {
        Content::Deleted {
            extra: Default::default(),
        }
    } else if let Some((kind, local)) = location {
        match shared_changes::build_body(tx, kind, local, None) {
            Ok(Some(fields)) => Content::Body { fields },
            Ok(None)
            | Err(
                rusqlite::Error::InvalidColumnType(..)
                | rusqlite::Error::FromSqlConversionFailure(..)
                | rusqlite::Error::Utf8Error(..),
            ) => {
                skip(tx, &row.id, "missing or malformed row body")?;
                shared_changes::take_notes(tx, &row.id)?;
                return Ok(counter);
            }
            Err(error) => return Err(error),
        }
    } else {
        let removal = legacy::waiting_removal(source, &row.id);
        let removal = if undo.is_some() {
            removal.unwrap_or_default()
        } else {
            removal?
        };
        removal.unwrap_or_else(|| Content::Removed {
            computers: Vec::new(),
            extra: Default::default(),
        })
    };
    let rank = if delete {
        Rank::DELETED
    } else {
        let tie = if notes.is_empty() {
            digest(&content)?
        } else {
            0
        };
        let ranked = evidence
            .filter(|_| order.next_seq != 0)
            .map(|old| legacy::rank(source, old, order, tie))
            .transpose();
        let rank = if undo.is_some() {
            // A damaged or absent undo record cannot certify the deciding
            // legacy revision of this body. Keep it below known versions.
            ranked.ok().flatten().map_or_else(
                || Rank {
                    tie,
                    ..Rank::default()
                },
                |(rank, _)| rank,
            )
        } else {
            let (rank, gap) = ranked?.ok_or(rusqlite::Error::InvalidQuery)?;
            if gap {
                legacy::mark_gap(tx, &row.id)?;
            }
            rank
        };
        shared_changes::advance_notes(rank, &notes, crate::memory_writes::now_ms(), || entropy(tx))?
    };
    let version =
        Version::new(row.id.clone(), rank, content).ok_or(rusqlite::Error::InvalidQuery)?;
    let (fits, malformed) = match mc_share::may_leave(&version, true, true) {
        Ok(fits) => (fits, false),
        Err(_) => (false, true),
    };
    if malformed {
        skip(tx, &row.id, "malformed version")?;
        shared_changes::take_notes(tx, &row.id)?;
        return Ok(counter);
    }
    let before = Row::default();
    let mut converted = Row::default();
    let export = fits && shared_changes::export_audience(tx, &version, fleet, false);
    converted.local(version, export);
    let counter = records::write_row(tx, &row.id, &before, &mut converted, counter)?;
    if !fits {
        tx.prepare_cached("UPDATE shared_rows SET oversize_rank = ?2 WHERE id = ?1")?
            .execute(params![row.id, rank.to_sortable()])?;
        tracing::warn!(global_id = row.id, "ck-mc: shared memories: converted version exceeds the message limit; keeping it private");
    }
    if last.is_some() {
        shared_changes::take_notes(tx, &row.id)?;
    }
    Ok(counter)
}

fn skip(tx: &Transaction<'_>, id: &str, reason: &'static str) -> rusqlite::Result<()> {
    tx.prepare_cached("INSERT INTO shared_conversion_skipped VALUES (?1, ?2)")?
        .execute(params![id, reason])?;
    tracing::warn!(
        global_id = id,
        reason,
        "ck-mc: shared memories: could not convert a row"
    );
    Ok(())
}
