//! When the texts in the summarizer's send records go.
//!
//! A row of `memory_stage_attempts` or `memory_check_attempts` keeps the
//! whole request, because a second turn whose answer never came is sent again
//! from it ([`super::turn_two`]). Once the row is settled nothing reads the
//! request's or the reply's text again, only the small members beside them:
//! the facts and items a stage carried, the pack and owner it ran for, the
//! verdicts of a check. So the statement that settles a row also removes its
//! texts ([`clear_stage`], [`CHECK_REQUEST`]).
//!
//! Two kinds of row are cleared later, by a walk in the background
//! ([`run`]): a failed attempt, whose texts are what explains the failure and
//! stay [`KEEP_FAILED_MS`], and a row settled by an older build or by the
//! plugin, whose first turns kept the chunk and the prompt as well.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::json;

use crate::agent_data::{busy::MOVE_RESERVATION, moved::waiting, Journal};
use crate::context_db::ContextDb;

/// How long the texts of a failed attempt stay readable, counted from the
/// send: no column says when a row was settled.
pub(super) const KEEP_FAILED_MS: i64 = 14 * 24 * 60 * 60 * 1000;

/// The metadata keys of the walk's position, one for each table: the last row
/// it passed.
pub(crate) const CURSOR: &str = "ck_mc_stored_text:";

const SCAN_ROWS: usize = 200;
const WRITE_HOLD: Duration = Duration::from_millis(25);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// A JSON column without the named members. Anything but JSON text is left as
/// it is.
macro_rules! without {
    ($column:literal, $members:literal) => {
        concat!(
            "CASE WHEN typeof(",
            $column,
            ") = 'text' AND json_valid(",
            $column,
            ") THEN json_remove(",
            $column,
            ", ",
            $members,
            ") ELSE ",
            $column,
            " END"
        )
    };
}

/// ck-mc stores only `prompt`; the other members are the plugin's.
const STAGE_REQUEST: &str = without!(
    "request_json",
    "'$.prompt', '$.chunk', '$.system', '$.formatInstruction', '$.toolSurface', '$.checkToolSurface'"
);
const STAGE_REPLY: &str = without!(
    "reply_json",
    "'$.text', '$.assistantText', '$.reasoning', '$.messages', '$.completedToolCalls',
     '$.curateMemoryToolCalls', '$.meta'"
);
pub(super) const CHECK_REQUEST: &str = without!(
    "request_json",
    "'$.prompt', '$.system', '$.input', '$.operands', '$.pairs'"
);
/// The verdicts stay: a decision asked for again reads them instead of
/// sending the check once more.
const CHECK_REPLY: &str = without!("reply_json", "'$.text', '$.reasoning', '$.messages'");

/// The assignments that remove a stage's texts where `when` holds, for the
/// update that settles it.
pub(super) fn clear_stage(when: &str) -> String {
    format!(
        "request_json = CASE WHEN {when} THEN {STAGE_REQUEST} ELSE request_json END,
         reply_json = CASE WHEN {when} THEN {STAGE_REPLY} ELSE reply_json END"
    )
}

/// One table the walk goes through.
struct Walk {
    table: &'static str,
    request: &'static str,
    reply: &'static str,
    /// The states nothing sends or answers from again. A row in any other
    /// state, one a later build added included, keeps its texts.
    settled: &'static str,
    /// Whether a move to another computer still compares the row.
    held: fn() -> String,
}

const WALKS: [Walk; 2] = [
    Walk {
        table: "memory_stage_attempts",
        request: STAGE_REQUEST,
        reply: STAGE_REPLY,
        settled: "'published', 'superseded', 'resolved', 'revoked', 'envelope_failed', 'expired',
                  'transport_failed', 'parse_failed', 'released_at_restart', 'released_on_pack_change'",
        held: held_by_a_move,
    },
    Walk {
        table: "memory_check_attempts",
        request: CHECK_REQUEST,
        reply: CHECK_REPLY,
        // A check is always built again from its decision, never from its
        // row, so one left open by a stage given up can go too.
        settled: "'resolved', 'transport_failed', 'in_flight'",
        held: || "?3 IS NULL".to_owned(),
    },
];

/// A chat's move carries the first turns whose facts still wait, and the next
/// move of the same chat refuses it when those rows no longer read the way the
/// last one left them. Such a row keeps its texts. A move reserves the facts
/// before it reads the rows, so asking for the reservation where the row is
/// written finds a move that began after `?3`, the chats the move journal
/// names, was read. A restored copy also compares these rows until its
/// runner opens the chat with Setup.
fn held_by_a_move() -> String {
    format!(
        "(s.stage = 'turn_one' AND s.state = 'published' AND EXISTS (
             SELECT 1 FROM memory_pending_facts f
              WHERE f.publication_id = s.publication_id AND {waiting}
                AND ((f.state = 'in_flight' AND substr(f.reserved_stage_key, 1, {length}) = '{MOVE_RESERVATION}')
                     OR EXISTS (SELECT 1 FROM json_each(?3) j
                                 WHERE json_extract(j.value, '$[0]') = s.harness
                                    AND json_extract(j.value, '$[1]') = s.session_id)
                     OR EXISTS (SELECT 1 FROM context_store_meta m
                                 WHERE m.key = '{restored}' || json_quote(s.session_id) || ':' || json_quote(s.harness)))))",
        waiting = waiting("f"),
        length = MOVE_RESERVATION.len(),
        restored = crate::agent_data::restored_baseline::PREFIX,
    )
}

/// The chats a move holds, released or installed, as JSON pairs of harness and
/// session id. `None` while the journal can't be read.
fn moved_chats(journal: &Journal) -> Option<String> {
    let contents = journal.contents()?;
    let chats: Vec<_> = contents
        .sessions
        .iter()
        .filter(|entry| {
            entry.moving.is_some() || entry.released.is_some() || entry.baseline.is_some()
        })
        .map(|entry| json!([entry.harness, entry.session]))
        .collect();
    Some(json!(chats).to_string())
}

/// After the runner opens a restored chat, let the next walk scrub its rows.
pub(crate) fn revisit_restored_chats(conn: &Connection) -> rusqlite::Result<()> {
    conn.prepare_cached("DELETE FROM schema_migrations_meta WHERE key = ?1")?
        .execute([format!("{CURSOR}memory_stage_attempts")])?;
    Ok(())
}

/// Clear old rows once the start is over, and look for newly aged ones once a
/// day. With nothing old enough that look reads one row of each table.
pub(crate) fn spawn(path: PathBuf, journal: Arc<Journal>) {
    tokio::spawn(async move {
        tokio::time::sleep(crate::upkeep::BOOT_QUIET).await;
        loop {
            let (path, journal) = (path.clone(), Arc::clone(&journal));
            let result = tokio::task::spawn_blocking(move || {
                run(
                    &path,
                    &|| moved_chats(&journal),
                    crate::memory_writes::now_ms(),
                )
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            let wait = match result {
                Ok(()) => DAY,
                Err(error) => {
                    tracing::warn!(%error, "ck-mc: clearing old summarizer requests will retry");
                    crate::upkeep::INTERVAL
                }
            };
            tokio::time::sleep(wait).await;
        }
    });
}

#[cfg(test)]
pub(crate) fn run_once_for_test(path: &Path, journal: &Journal, now_ms: i64) -> Result<(), String> {
    run(path, &|| moved_chats(journal), now_ms)
}

fn run(path: &Path, moved: &dyn Fn() -> Option<String>, now_ms: i64) -> Result<(), String> {
    let db = ContextDb::open_background(path)?;
    // The first walk can free hundreds of megabytes at once, and it may take
    // the store long to use those pages again. Without zeros in them the texts
    // could be read in the file even after their chat was erased.
    db.with_connection(|conn| conn.pragma_update(None, "secure_delete", 1))
        .map_err(|error| error.to_string())?;
    let started = Instant::now();
    let (mut rows_read, mut rows_cleared) = (0, 0);
    for walk in &WALKS {
        loop {
            // Read again for every batch: a move can start during the walk.
            let Some(moved) = moved() else {
                return Ok(());
            };
            let batch_started = Instant::now();
            let progress = db
                .with_connection(|conn| {
                    batch(conn, walk, &moved, now_ms - KEEP_FAILED_MS, WRITE_HOLD)
                })
                .map_err(|error| error.to_string())?;
            rows_read += progress.read;
            rows_cleared += progress.cleared;
            if progress.done {
                break;
            }
            // Other writers get at least as much time as the batch took.
            std::thread::sleep(batch_started.elapsed().max(WRITE_HOLD));
        }
    }
    if rows_cleared > 0 {
        tracing::info!(
            rows_read,
            rows_cleared,
            elapsed_ms = %started.elapsed().as_millis(),
            "ck-mc: cleared the texts of old summarizer requests"
        );
    }
    Ok(())
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Progress {
    done: bool,
    read: usize,
    cleared: usize,
}

/// Go through the next rows sent before `before`, in the order they were
/// stored, and stop at the first later one. Which rows hold a text is found
/// out before the write lock is taken.
///
/// A stage given up after the cursor passes clears its own texts, a failed
/// one too once it is this old. First turns a move still compares keep their
/// texts. Opening a restored chat resets the stages cursor so the next walk
/// revisits its texts without looking up stages during the runner's Setup.
fn batch(
    conn: &mut Connection,
    walk: &Walk,
    moved: &str,
    before: i64,
    hold: Duration,
) -> rusqlite::Result<Progress> {
    let Walk {
        table,
        request,
        reply,
        settled,
        held,
    } = walk;
    let held = held();
    let key = format!("{CURSOR}{table}");
    let read_cursor = |conn: &Connection| {
        conn.prepare_cached(
            "SELECT CAST(value AS INTEGER) FROM schema_migrations_meta WHERE key = ?1",
        )?
        .query_row([&key], |row| row.get::<_, i64>(0))
        .optional()
    };
    let recorded = read_cursor(conn)?;
    let stored = recorded.unwrap_or(0);
    let newest: i64 = conn.query_row(
        &format!("SELECT COALESCE(MAX(rowid), 0) FROM {table}"),
        [],
        |row| row.get(0),
    )?;
    // SQLite gives the ids of deleted newest rows to the next ones, so a
    // position past the last row would pass over new rows.
    let cursor = stored.min(newest);
    let mut page: Vec<(i64, bool)> = Vec::new();
    let mut more = false;
    {
        let mut statement = conn.prepare_cached(&format!(
            "SELECT s.rowid, CASE WHEN s.started_at >= ?2 THEN NULL
                 ELSE s.state IN ({settled}) AND NOT {held}
                      AND (request_json IS NOT {request} OR reply_json IS NOT {reply}) END
               FROM {table} s WHERE s.rowid > ?1 ORDER BY s.rowid LIMIT ?4"
        ))?;
        let mut rows = statement.query(params![cursor, before, moved, SCAN_ROWS as i64])?;
        while let Some(row) = rows.next()? {
            let Some(holds_text) = row.get::<_, Option<bool>>(1)? else {
                break;
            };
            page.push((row.get(0)?, holds_text));
            more = page.len() == SCAN_ROWS;
        }
    }
    let Some(&(mut last, _)) = page.last() else {
        if cursor < stored {
            conn.execute(
                "UPDATE schema_migrations_meta SET value = ?2 WHERE key = ?1 AND CAST(value AS INTEGER) = ?3",
                params![key, cursor, stored],
            )?;
        }
        return Ok(Progress {
            done: true,
            ..Progress::default()
        });
    };
    let mut progress = Progress {
        read: page.len(),
        ..Progress::default()
    };
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if read_cursor(&tx)? != recorded {
        // The runner may have opened a restored chat during the read-only scan.
        // Do not advance it past the rows that now need to be revisited.
        return Ok(Progress::default());
    }
    let locked = Instant::now();
    {
        let mut clear = tx.prepare_cached(&format!(
            "UPDATE {table} AS s SET request_json = {request}, reply_json = {reply}
              WHERE s.rowid = ?1 AND s.started_at < ?2 AND s.state IN ({settled}) AND NOT {held}"
        ))?;
        for (index, (rowid, _)) in page.iter().enumerate().filter(|(_, row)| row.1) {
            // Each batch clears at least one row, so a slow one can't keep
            // the walk in place.
            if progress.cleared > 0 && locked.elapsed() >= hold {
                last = page[index - 1].0;
                progress.read = index;
                more = true;
                break;
            }
            progress.cleared += clear.execute(params![rowid, before, moved])?;
        }
    }
    store_cursor(&tx, &key, last)?;
    tx.commit()?;
    progress.done = !more;
    Ok(progress)
}

fn store_cursor(conn: &Connection, key: &str, rowid: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO schema_migrations_meta(key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, rowid.to_string()],
    )
    .map(drop)
}

#[cfg(test)]
#[path = "stored_text_tests.rs"]
mod tests;
