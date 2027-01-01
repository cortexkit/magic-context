//! Bounded project upkeep for the module's own session-history vectors.

use super::*;
use crate::chunk_embedding::{self, FtsRow, Window, SUMMARY_WINDOW};
use crate::storage_name::{rows_through, storage_of, StorageId, StorageName};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use tokio::time::Instant;

mod position;
pub use position::move_chunk_cursor;
use position::Position;

/// How many summaries a round reads before it stores its position again.
const CURSOR_STEP: usize = 64;
const VECTOR_BATCH: usize = 16;
/// A round ends when the endpoint has refused this many summaries in a row.
/// One that takes nothing at all, such as with a wrong model name, is not
/// asked for every summary.
const REFUSED_IN_A_ROW: usize = 3;
// At 250 ms per request the generated backlog drained about 320 summaries in
// 90 seconds. Bound fast providers by attempts and slow ones by elapsed time
// so the project leaves time for the rest of the 15-minute upkeep round.
const CHUNK_BUDGET: Budget = Budget {
    summaries: 320,
    time: Duration::from_secs(90),
};

/// How long the summaries already looked at are left alone once a lap over
/// all of them ended. A lap reads the record of every message they cover, so a
/// project with a long history would keep a computer busy with laps that find
/// nothing. The price: vectors that go out of date after their summary was
/// looked at wait this long. Search still finds such a summary by its words.
const FULL_LAP_MS: i64 = 6 * 60 * 60 * 1000;

/// What the rounds of one project and model leave for the next one. It lives
/// only in memory: after a restart one lap reads everything again. A change of
/// the model or of its window size changes the model's id, and so starts from
/// nothing too.
#[derive(Clone, Default)]
struct Rounds {
    /// The summaries earlier rounds found up to date, each with the [`stamp`]
    /// of what that answer was read from. While the stamp is the same, reading
    /// the messages and cutting them into windows again would end the same way.
    up_to_date: HashMap<i64, Stamp>,
    /// The summaries a round passed without that answer and without saving
    /// their vectors: their messages were not indexed yet, or the endpoint gave
    /// nothing for them. Every round tries them again.
    open: BTreeSet<i64>,
    /// The last of them a round tried. The next one goes on below it, so the
    /// first ones can't use up every round.
    open_at: Option<i64>,
    /// Summaries to look at in their place among the others, although the
    /// position lies behind them: those of a chat that was opened during or
    /// after the lap, and one whose vectors a round's end cut short.
    late: BTreeSet<i64>,
    /// When the lap going on started, once one started at the newest summary.
    lap: Option<i64>,
    /// When the last lap that reached the end started.
    lapped: Option<i64>,
}

static ROUNDS: LazyLock<Resume<Rounds>> = LazyLock::new(Resume::default);

type Stamp = [u8; 32];

/// What was talked about in the last day should be found by meaning soon.
/// Older history can wait for a laptop to be plugged in.
const RECENT_MS: i64 = 24 * 60 * 60 * 1000;

#[derive(Debug, PartialEq, Eq)]
struct Source {
    id: i64,
    harness: String,
    session: String,
    start: i64,
    end: i64,
    title: String,
    body: String,
    /// When it was written, in Unix milliseconds.
    written: i64,
    rows: Vec<FtsRow>,
}

/// The summary without its messages, and the name those are stored under.
/// `None` while it can't be embedded.
fn summary(conn: &Connection, id: i64) -> rusqlite::Result<Option<(Source, StorageName)>> {
    let source = conn
        .query_row(
            &format!(
                "SELECT id, harness, session_id, start_message, end_message, title,
                        {}, created_at FROM compartments
                  WHERE id = ?1 AND NOT {}",
                crate::context_migrations::summary_search_123::body("compartments"),
                crate::preset::HistorySource::is_clean_slate("compartments"),
            ),
            [id],
            |row| {
                Ok(Source {
                    id: row.get(0)?,
                    harness: row.get(1)?,
                    session: row.get(2)?,
                    start: row.get(3)?,
                    end: row.get(4)?,
                    title: row.get(5)?,
                    body: row.get(6)?,
                    written: row.get(7)?,
                    rows: Vec::new(),
                })
            },
        )
        .optional()?;
    let Some(source) = source else {
        return Ok(None);
    };
    // A name the chat left has no messages to embed.
    let Some(name) = storage_of(conn, &source.harness, &source.session)? else {
        return Ok(None);
    };
    // The indexer has marked rows of this summary out of date. Its vectors
    // wait until it has read those messages again.
    if source.end > rows_through(conn, &name)? {
        return Ok(None);
    }
    if !mapped(conn, name.id(), source.start, source.end)? {
        return Ok(None);
    }
    Ok(Some((source, name)))
}

fn messages(
    conn: &Connection,
    source: &Source,
    name: &StorageName,
) -> rusqlite::Result<Vec<FtsRow>> {
    let mut statement = conn.prepare_cached(
        "SELECT map.message_ordinal, fts.role, fts.content
         FROM message_fts_rowid_map AS map CROSS JOIN message_history_fts AS fts
           ON fts.rowid = map.fts_rowid
         WHERE map.session_id = ?1 AND map.message_ordinal BETWEEN ?2 AND ?3
           AND fts.role IN ('user', 'assistant') ORDER BY map.message_ordinal ASC",
    )?;
    let rows = statement
        .query_map(params![name.id(), source.start, source.end], |row| {
            Ok(FtsRow {
                ordinal: row.get(0)?,
                role: row.get(1)?,
                content: crate::cjk::restore(row.get(2)?),
            })
        })?
        .collect();
    rows
}

fn source(conn: &Connection, id: i64) -> rusqlite::Result<Option<Source>> {
    let Some((mut source, name)) = summary(conn, id)? else {
        return Ok(None);
    };
    source.rows = messages(conn, &source, &name)?;
    Ok(Some(source))
}

/// A digest of everything that decides whether the summary's vectors are up
/// to date, without the text of its messages: for that it takes the hash and
/// time the indexer stored with each one. `None` when a message has no such
/// record, as some that came from the older plugin have none, because then
/// only the text itself can tell.
fn stamp(
    conn: &Connection,
    source: &Source,
    name: &StorageName,
    project: &str,
    model: &str,
) -> rusqlite::Result<Option<Stamp>> {
    type Message = (i64, i64, Option<String>, Option<(String, String, i64)>);
    let mut statement = conn.prepare_cached(
        "SELECT map.message_ordinal, map.fts_rowid, source.message_id, source.role,
                source.normalized_content_hash, source.updated_at
         FROM message_fts_rowid_map AS map LEFT JOIN message_history_source AS source
           ON source.session_id = map.session_id AND source.message_ordinal = map.message_ordinal
         WHERE map.session_id = ?1 AND map.message_ordinal BETWEEN ?2 AND ?3
         ORDER BY map.message_ordinal, source.message_id",
    )?;
    let messages: Vec<Message> = statement
        .query_map(params![name.id(), source.start, source.end], |row| {
            let id: Option<String> = row.get(2)?;
            let record = match id {
                Some(_) => Some((row.get(3)?, row.get(4)?, row.get(5)?)),
                None => None,
            };
            Ok((row.get(0)?, row.get(1)?, id, record))
        })?
        .collect::<rusqlite::Result<_>>()?;
    if messages.iter().any(|(_, _, id, _)| id.is_none()) {
        return Ok(None);
    }
    let all = serde_json::to_vec(&(
        (&source.harness, &source.session, source.start, source.end),
        (&source.title, &source.body),
        (name.harness(), name.session()),
        messages,
        stored_windows(conn, source, project, model)?,
    ))
    .expect("a stamp's parts serialize");
    Ok(Some(Sha256::digest(all).into()))
}

fn mapped(conn: &Connection, stored: &StorageId, start: i64, end: i64) -> rusqlite::Result<bool> {
    if end < start {
        return Ok(true);
    }
    let complete: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM message_fts_rowid_map_backfill_state WHERE id = 1 AND completed = 1)",
        [], |row| row.get(0),
    )?;
    if complete {
        return Ok(true);
    }
    let empty_hash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let (count, expected, mapped): (i64, i64, i64) = conn.query_row(
        "SELECT COUNT(DISTINCT source.message_ordinal),
                COUNT(DISTINCT CASE WHEN source.role IN ('user', 'assistant') AND source.normalized_content_hash != ?1 THEN source.message_ordinal END),
                COUNT(DISTINCT CASE WHEN source.role IN ('user', 'assistant') AND source.normalized_content_hash != ?1 AND map.fts_rowid IS NOT NULL THEN source.message_ordinal END)
         FROM message_history_source source LEFT JOIN message_fts_rowid_map map
           ON map.session_id = source.session_id AND map.message_ordinal = source.message_ordinal
         WHERE source.session_id = ?2 AND source.message_ordinal BETWEEN ?3 AND ?4",
        params![empty_hash, stored, start, end], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    Ok(count == end - start + 1 && expected == mapped)
}

/// The windows the summary has vectors for, each with the hash of its text.
fn stored_windows(
    conn: &Connection,
    source: &Source,
    project: &str,
    model: &str,
) -> rusqlite::Result<Vec<(usize, String)>> {
    let mut statement = conn.prepare_cached(
        "SELECT window_index, chunk_hash FROM compartment_chunk_embeddings
         WHERE compartment_id = ?1 AND model_id = ?2 AND project_path = ?3 ORDER BY window_index",
    )?;
    let rows = statement
        .query_map(params![source.id, model, project], |row| {
            Ok((
                mc_base::storage_values::read_unsigned::<usize>(row, 0)?,
                row.get::<_, String>(1)?,
            ))
        })?
        .collect();
    rows
}

#[derive(Debug)]
pub struct DrainReport {
    pub windows: usize,
    pub summaries: usize,
    pub stop: ChunkStop,
    pub backlog: bool,
}

#[derive(Clone, Copy)]
struct Budget {
    summaries: usize,
    time: Duration,
}

pub(super) async fn embed(
    db: &ContextDb,
    project: &str,
    provider: &Provider,
    clock: &(impl Fn() -> i64 + Sync),
    owned: &(impl Fn() -> Vec<(String, String)> + Sync),
) -> Option<DrainReport> {
    drain(
        db,
        project,
        provider,
        clock,
        owned,
        CHUNK_BUDGET,
        Instant::now,
    )
    .await
}

/// The ids of these chats' summaries between two others, in order. Each chat
/// is read on its own through its index, so the scan costs what the project's
/// chats hold rather than what the store holds, and other callers get the
/// shared connection in between.
fn summaries_between(
    db: &ContextDb,
    scope: &[(String, String)],
    (above, below): (i64, i64),
) -> rusqlite::Result<BTreeSet<i64>> {
    let mut ids = BTreeSet::new();
    for (harness, session) in scope {
        db.with_connection(|conn| -> rusqlite::Result<()> {
            let mut statement = conn.prepare_cached(
                "SELECT id FROM compartments
                 WHERE session_id = ?1 AND harness = ?2 AND id > ?3 AND id < ?4",
            )?;
            let rows =
                statement.query_map(params![session, harness, above, below], |row| row.get(0))?;
            for id in rows {
                ids.insert(id?);
            }
            Ok(())
        })?;
    }
    Ok(ids)
}

/// The summaries of these chats that the position has not looked at.
fn not_looked_at(
    db: &ContextDb,
    scope: &[(String, String)],
    position: &Position,
) -> rusqlite::Result<BTreeSet<i64>> {
    let mut ids = BTreeSet::new();
    for gap in position.gaps() {
        ids.append(&mut summaries_between(db, scope, gap)?);
    }
    Ok(ids)
}

async fn drain(
    db: &ContextDb,
    project: &str,
    provider: &Provider,
    clock: &(impl Fn() -> i64 + Sync),
    owned: &(impl Fn() -> Vec<(String, String)> + Sync),
    budget: Budget,
    now: impl Fn() -> Instant,
) -> Option<DrainReport> {
    let deadline = now() + budget.time;
    let scope = owned();
    if scope.is_empty() {
        return None;
    }
    let model = provider.chunk_model_id();
    let stored = db.with_connection(|conn| Position::read(conn, project, &model));
    let Ok(mut position) = stored else {
        return Some(DrainReport {
            windows: 0,
            summaries: 0,
            stop: ChunkStop::StoreError,
            backlog: false,
        });
    };
    let mut stored = position.clone();
    let mut store = |position: &Position| {
        if stored != *position {
            stored = position.clone();
            let _ = db.with_connection(|conn| position.store(conn, project, &model));
        }
    };
    let mut rounds = ROUNDS.get(db, project, &model).unwrap_or_default();
    let started_at = clock();
    let resting = rounds
        .lapped
        .is_some_and(|lap| (0..FULL_LAP_MS).contains(&(started_at - lap)));
    // A chat opened since the lap started can have summaries behind the
    // position that nothing has looked at.
    if !position.is_new() {
        let mut joined = position.clone();
        let new = joined.join(&scope);
        if !new.is_empty() {
            if let Ok(ids) = summaries_between(db, &new, (0, i64::MAX)) {
                rounds
                    .late
                    .extend(ids.into_iter().filter(|id| position.contains(*id)));
                position = joined;
            }
        }
    }
    let mut open = Vec::new().into_iter();
    if resting {
        let (below, others): (Vec<i64>, Vec<i64>) = rounds
            .open
            .iter()
            .rev()
            .partition(|id| rounds.open_at.is_some_and(|at| **id < at));
        open = [below, others].concat().into_iter();
    }
    let mut allow_wrap = !resting && !position.is_new();
    let mut candidates = Vec::new().into_iter();
    let mut at_end = false;
    let (mut attempted, mut saved, mut summaries, mut read) = (0, 0, 0, 0_usize);
    let mut refused = 0;
    let mut interrupted = false;
    let stop = 'scan: loop {
        if attempted >= budget.summaries {
            break ChunkStop::Budget;
        }
        if now() >= deadline {
            break ChunkStop::Deadline;
        }
        // Move on even past a summary that is up to date or whose messages
        // are not all in the search index yet, so one that waits for the
        // indexer can't hold up the others or later repairs.
        let id = if let Some(id) = candidates.next() {
            position.look(id);
            rounds.late.remove(&id);
            id
        } else if at_end {
            // The open ones lie behind the position and don't move it.
            let Some(id) = open.next() else {
                break ChunkStop::Done;
            };
            rounds.open_at = Some(id);
            id
        } else {
            let mut page = not_looked_at(db, &scope, &position);
            // A new lap starts only at the start of a round, never back into
            // work from this round.
            if allow_wrap && rounds.late.is_empty() && matches!(&page, Ok(ids) if ids.is_empty()) {
                position.start(&scope);
                page = not_looked_at(db, &scope, &position);
            }
            allow_wrap = false;
            let Ok(mut page) = page else {
                break ChunkStop::StoreError;
            };
            if position.is_new() {
                // The page holds every summary of the project's chats.
                position.start(&scope);
                rounds.up_to_date.retain(|id, _| page.contains(id));
                rounds.open.retain(|id| page.contains(id));
                rounds.late.clear();
                rounds.lap = Some(started_at);
            }
            page.extend(&rounds.late);
            at_end = page.is_empty();
            candidates = page.into_iter().rev().collect::<Vec<_>>().into_iter();
            continue;
        };
        // Until it is found up to date or its vectors are saved.
        rounds.open.insert(id);
        type Found = Option<(Source, Option<Stamp>, bool)>;
        let found = db.with_connection(|conn| -> rusqlite::Result<Found> {
            let Some((mut source, name)) = summary(conn, id)? else {
                return Ok(None);
            };
            // Taken before the messages are read: a change between the two
            // leaves an old stamp, which the next round won't find again.
            let stamp = stamp(conn, &source, &name, project, &model)?;
            let known = stamp.is_some() && stamp.as_ref() == rounds.up_to_date.get(&id);
            if !known {
                source.rows = messages(conn, &source, &name)?;
            }
            Ok(Some((source, stamp, known)))
        });
        let (snapshot, stamp) = match found {
            Ok(Some((_, _, true))) => {
                rounds.open.remove(&id);
                continue;
            }
            Ok(Some((snapshot, stamp, false))) => (snapshot, stamp),
            _ => {
                rounds.up_to_date.remove(&id);
                continue;
            }
        };
        rounds.up_to_date.remove(&id);
        // A round that dies between two stored positions only reads the
        // summaries behind the last one again.
        read += 1;
        if read.is_multiple_of(CURSOR_STEP) {
            store(&position);
        }
        let raw = chunk_embedding::canonical_text(&snapshot.rows);
        let limit = provider.chunk_max_input_tokens();
        // Lines numbered outside the summary's range can't be placed, so such
        // a text has no windows, like an empty one.
        let mut windows =
            chunk_embedding::windows(&raw, snapshot.start, snapshot.end, limit).unwrap_or_default();
        let text = chunk_embedding::summary_fallback(&snapshot.title, &snapshot.body, "");
        windows.extend(chunk_embedding::summary_window(
            &text,
            snapshot.start,
            snapshot.end,
            limit,
            SUMMARY_WINDOW,
        ));
        let Ok(stored) =
            db.with_connection(|conn| stored_windows(conn, &snapshot, project, &model))
        else {
            break ChunkStop::StoreError;
        };
        let missing: Vec<_> = windows
            .iter()
            .filter(|w| {
                stored
                    .binary_search_by_key(&w.window_index, |(index, _)| *index)
                    .ok()
                    .is_none_or(|at| stored[at].1 != w.chunk_hash)
            })
            .collect();
        if missing.is_empty() && stored.len() == windows.len() {
            rounds.open.remove(&id);
            if let Some(stamp) = stamp {
                rounds.up_to_date.insert(id, stamp);
            }
        } else {
            // Before summaries had their own slot, a summary with no raw
            // text could already have a vector for this exact input. Move
            // that vector to its stable slot instead of sending it again.
            let reused = missing.last().filter(|w| w.window_index == SUMMARY_WINDOW)
                .and_then(|w| stored.iter().find(|(_, hash)| hash == &w.chunk_hash))
                .and_then(|(index, hash)| db.with_connection(|conn| {
                    conn.query_row(
                        "SELECT vector FROM compartment_chunk_embeddings
                         WHERE compartment_id=?1 AND project_path=?2 AND model_id=?3 AND window_index=?4
                           AND chunk_hash=?5",
                        params![snapshot.id, project, model, *index as i64, hash],
                        |row| row.get::<_, Vec<u8>>(0),
                    ).ok().and_then(|blob| crate::embedding::decode(&blob))
                }));
            let send = &missing[..missing.len() - usize::from(reused.is_some())];
            // Charge attempts, not saves: empty slots and concurrent edits
            // still spend provider capacity. Current hashes cost no attempt.
            attempted += usize::from(!send.is_empty());
            // The request can take long, and a summary that keeps failing
            // must not be the first one again after a restart.
            store(&position);
            let mut vectors: Vec<Option<Vec<f32>>> = Vec::with_capacity(missing.len());
            let mut end = None;
            for batch in send.chunks(VECTOR_BATCH) {
                if now() >= deadline {
                    end = Some(ChunkStop::Deadline);
                    break;
                }
                if !owned().contains(&(snapshot.harness.clone(), snapshot.session.clone())) {
                    continue 'scan;
                }
                let texts = batch.iter().map(|w| w.text.clone()).collect::<Vec<_>>();
                let answer = if started_at - snapshot.written < RECENT_MS {
                    provider.embed_documents_until(&texts, deadline).await
                } else {
                    provider
                        .embed_documents_that_can_wait(&texts, deadline)
                        .await
                };
                match answer {
                    Ok(answer) => {
                        refused = 0;
                        let whole = answer.iter().all(Option::is_some);
                        vectors.extend(answer);
                        if !whole {
                            // A missing window is not a refusal. This summary
                            // stays open, and later ones get a chance this
                            // round, unless the time for it is what ran out.
                            end = (now() >= deadline).then_some(ChunkStop::Deadline);
                            break;
                        }
                    }
                    // The endpoint refuses what this summary carries, such as
                    // a window over its input limit. Others may pass.
                    Err(DocumentsFailure::Refused) if refused + 1 < REFUSED_IN_A_ROW => {
                        refused += 1;
                        break;
                    }
                    Err(_) => {
                        end = Some(ChunkStop::Refusal);
                        break;
                    }
                }
            }
            if end == Some(ChunkStop::Deadline) && !at_end {
                interrupted = true;
                // The next round goes on with this summary, but only while
                // each round gets it further.
                if vectors.iter().any(Option::is_some) {
                    rounds.late.insert(id);
                }
            }
            vectors.resize(send.len(), None);
            if reused.is_some() {
                vectors.push(reused);
            }
            // What the provider gave is saved even when windows are missing.
            // The next round finds those rows by their hashes and asks only
            // for the rest.
            let ready: Vec<(&Window, Vec<f32>)> = missing
                .iter()
                .zip(vectors)
                .filter_map(|(window, vector)| Some((*window, vector?)))
                .collect();
            let complete = ready.len() == missing.len();
            if ready.is_empty() && !complete {
                match end {
                    Some(stop) => break stop,
                    None => continue,
                }
            }
            match save(
                db,
                project,
                &model,
                &snapshot,
                &windows,
                &ready,
                clock(),
                owned,
            ) {
                Ok(count) => {
                    if count > 0 && complete {
                        rounds.open.remove(&id);
                        summaries += 1;
                    }
                    saved += count;
                }
                Err(error) => {
                    tracing::warn!(target: "mc_module::upkeep::chunks",
                        %project,
                        %error,
                        "ck-mc: upkeep could not save history vectors"
                    );
                    break ChunkStop::StoreError;
                }
            }
            if let Some(stop) = end {
                break stop;
            }
        }
    };
    // A refusal at the last summary ends the lap too: nothing was left to
    // look at, and the refused ones are open, so every round tries them
    // again. Otherwise an endpoint that always refuses the newest summaries
    // would make each round start a new lap.
    let has_candidates = !candidates.as_slice().is_empty();
    let refused_at_end = stop == ChunkStop::Refusal && !has_candidates;
    if stop == ChunkStop::Done || refused_at_end {
        position.finish();
        if let Some(lap) = rounds.lap.take() {
            rounds.lapped = Some(lap);
        }
    }
    store(&position);
    ROUNDS.set(db, project, &model, Some(rounds));
    // Keep draining only while a budget-bound round saved vectors and the
    // forward scan still has work. Old retries, including unindexed messages,
    // are not a new lap. With no saved vectors the loop must rest.
    let backlog = matches!(stop, ChunkStop::Budget | ChunkStop::Deadline)
        && saved > 0
        && (has_candidates || interrupted);
    Some(DrainReport {
        windows: saved,
        summaries,
        stop,
        backlog,
    })
}

#[allow(clippy::too_many_arguments)]
fn save(
    db: &ContextDb,
    project: &str,
    model: &str,
    snapshot: &Source,
    windows: &[Window],
    ready: &[(&Window, Vec<f32>)],
    now: i64,
    owned: &(impl Fn() -> Vec<(String, String)> + Sync),
) -> rusqlite::Result<usize> {
    // Each transaction writes at most one request's worth of rows. No HTTP or
    // tokenization runs under the write lock. A summary with windows still
    // missing has a different window count or hash set, by which a later round
    // finds what to add.
    let valid = |conn: &Connection| -> rusqlite::Result<bool> {
        Ok(
            owned().contains(&(snapshot.harness.clone(), snapshot.session.clone()))
                && source(conn, snapshot.id)?.as_ref() == Some(snapshot),
        )
    };
    let mut count = 0;
    for batch in ready.chunks(VECTOR_BATCH) {
        let blobs: Vec<_> = batch.iter().map(|(_, vector)| encode(vector)).collect();
        let written = db.with_connection(|conn| -> rusqlite::Result<Option<usize>> {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if !valid(&tx)? {
                return Ok(None);
            }
            let mut written = 0;
            for ((w, vector), blob) in batch.iter().zip(blobs) {
                written += tx.execute(
                    "INSERT INTO compartment_chunk_embeddings
                     (compartment_id, session_id, project_path, harness, window_index, start_ordinal, end_ordinal, chunk_hash, model_id, dims, vector, created_at)
                      VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                      ON CONFLICT(compartment_id, model_id, window_index) DO UPDATE SET
                        session_id=excluded.session_id, project_path=excluded.project_path,
                        harness=excluded.harness, start_ordinal=excluded.start_ordinal,
                        end_ordinal=excluded.end_ordinal, chunk_hash=excluded.chunk_hash,
                        dims=excluded.dims, vector=excluded.vector, created_at=excluded.created_at
                      WHERE chunk_hash <> excluded.chunk_hash OR project_path <> excluded.project_path",
                    params![snapshot.id, snapshot.session, project, snapshot.harness, w.window_index as i64,
                        w.start_ordinal, w.end_ordinal, w.chunk_hash, model, vector.len() as i64, blob, now],
                )?;
            }
            tx.commit()?;
            Ok(Some(written))
        })?;
        let Some(written) = written else {
            return Ok(0);
        };
        count += written;
    }
    let has_summary_slot = windows
        .last()
        .is_some_and(|w| w.window_index == SUMMARY_WINDOW);
    let contiguous = windows.len() - usize::from(has_summary_slot);
    loop {
        let deleted = db.with_connection(|conn| -> rusqlite::Result<Option<usize>> {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if !valid(&tx)? { return Ok(None); }
            let count = tx.execute(
                "DELETE FROM compartment_chunk_embeddings WHERE id IN (
                   SELECT id FROM compartment_chunk_embeddings WHERE compartment_id = ?1 AND model_id = ?2
                      AND window_index >= ?3 AND (?5 = 0 OR window_index <> ?6) LIMIT ?4)",
                params![snapshot.id, model, contiguous as i64, VECTOR_BATCH as i64, has_summary_slot, SUMMARY_WINDOW as i64],
            )?;
            tx.commit()?;
            Ok(Some(count))
        })?;
        match deleted {
            Some(VECTOR_BATCH) => continue,
            Some(_) => return Ok(count),
            None => return Ok(0),
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
