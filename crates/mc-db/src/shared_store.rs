//! SQLite implementation of the small hub's local store.

mod busy;
pub mod change_over;
mod display;
mod erasure;
mod health;
mod incoming;
mod log;
mod projection;
pub(crate) mod records;
pub mod restore;
mod snapshot;

#[cfg(test)]
mod tests;

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use mc_share::{
    store::{CarriedTotals, MailboxLog, RememberedMessage, State, Store, Unavailable, Update},
    Entropy, Rank, Version,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction};

use crate::context_db::{ContextDb, WriteBegin, WriteBeginError};
use crate::shared_changes::{self, BatchBudget, ProjectEligibility, Settled};

pub use self::records::damaged_versions;
use self::records::{
    carried, get_row, remember_carried, save_state, settle, state_and_change, write_row,
    CARRIED_COLUMNS,
};
pub use self::snapshot::SqliteSnapshot;
pub(crate) use display::{clear_undisplayed, is_undisplayed};
pub use erasure::{erase, erase_reviewed, erasure_generation, invalidate_publication, overwriting};
pub use health::SharingCounts;
pub use projection::hide_target;
pub use projection::TableProjection;

/// A review can certify only the displayed body the hub holds. Use the same
/// version decoder as the live engine; a stored tombstone is not a body.
pub fn settled_body(conn: &Connection, global_id: &str) -> rusqlite::Result<bool> {
    conn.prepare_cached(
        "SELECT shared_rank, shared_body FROM shared_rows
          WHERE id = ?1 AND shared_rank IS NOT NULL
            AND (credit_number IS NOT NULL OR credit_file IS NOT NULL)
            AND private_rank IS NULL AND oversize_rank IS NULL AND undisplayed_rank IS NULL
            AND NOT EXISTS (SELECT 1 FROM shared_changes WHERE global_id = ?1)",
    )?
    .query_row([global_id], |row| {
        Ok(
            records::sound_version(row, global_id, 0, 1)?.is_some_and(|(version, _)| {
                matches!(version.content(), mc_share::Content::Body { .. })
            }),
        )
    })
    .optional()
    .map(|body| body.unwrap_or(false))
}

/// The current applied cursor, for app reviews that report their read position.
pub fn mailbox_position(conn: &Connection) -> rusqlite::Result<u64> {
    state_and_change(conn).map(|(state, _)| state.position.number)
}

/// Whether any work remains for this reviewed removal, not for newer versions
/// under the same id. A newer winner means no work remains for this removal.
pub fn removal_pending(conn: &Connection, id: &str, removal: &str) -> rusqlite::Result<bool> {
    let row = records::get_row(conn, id)?;
    Ok(row.winner().is_some_and(|version| {
        matches!(version.content(), mc_share::Content::Removed { extra, .. }
            if extra.get("removal_id").and_then(serde_json::Value::as_str) == Some(removal))
            && (row.shared.as_ref() != Some(version) || row.credit.is_none())
    }))
}

/// Offline estimate of queued work, without a live fleet eligibility scan.
pub fn queued_changes(conn: &Connection) -> rusqlite::Result<u64> {
    conn.prepare_cached(&format!(
        "SELECT (SELECT count(*) FROM {PENDING_INDEX} WHERE {PENDING})
          + (SELECT count(DISTINCT global_id) FROM shared_changes INDEXED BY shared_changes_row)"
    ))?
    .query_row([], |row| row.get::<_, i64>(0).map(|count| count as u64))
}

/// Recheck export just before sending. A received unknown placement may be
/// relayed, but its exact rank must still match the recorded receipt.
pub fn may_relay(conn: &Connection, version: &Version, fleet: Option<&ProjectEligibility>) -> bool {
    let received = conn
        .prepare_cached("SELECT received_rank IS ?2 FROM shared_rows WHERE id = ?1")
        .and_then(|mut statement| {
            statement.query_row(params![version.id(), version.rank().to_sortable()], |row| {
                row.get(0)
            })
        })
        .unwrap_or(false);
    shared_changes::may_export(conn, version, fleet, received)
}

/// Projection of changed winners into local tables. Each id whose visible
/// winner differs gets one call per committed chunk, from the winner before
/// that chunk to its final winner (including a private overlay). Calls run in
/// id order, after that id's version is stored; later ids may not exist yet.
/// A refusal rolls back this chunk, not earlier chunks. The stream cursor and
/// completed-envelope bookkeeping advance only when the last chunk commits.
pub trait WinnerHook: Send + Sync {
    /// Why the local tables cannot display this version, if its body uses an
    /// unknown convention. The store still retains and credits the version.
    fn undisplayable_reason(&self, _version: &Version) -> Option<&'static str> {
        None
    }

    /// Recognize a row constraint that refuses projection, as distinct from
    /// infrastructure errors, which must roll back and retry the chunk.
    fn row_constraint(&self, _error: &rusqlite::Error) -> Option<&'static str> {
        None
    }

    /// Begin projection before writing the first version in this chunk.
    fn begin(&self, _tx: &Transaction<'_>) -> rusqlite::Result<()> {
        Ok(())
    }

    fn changed(
        &self,
        tx: &Transaction<'_>,
        old: Option<&Version>,
        new: Option<&Version>,
    ) -> rusqlite::Result<()>;

    /// Empty the damaged local row this version replaces, so that it can be
    /// written over. Projection reads the row it replaces first.
    fn clear_unreadable(&self, _tx: &Transaction<'_>, _new: &Version) -> rusqlite::Result<()> {
        Ok(())
    }

    /// Finish work that needs the completed batch, before the commit.
    fn finish(&self, tx: &Transaction<'_>) -> rusqlite::Result<()>;

    /// The winner's eligibility to share changed without changing its rank.
    fn placement_changed(&self, _tx: &Transaction<'_>, _version: &Version) -> rusqlite::Result<()> {
        Ok(())
    }

    /// Dispatch reload hints after a chunk commits, even before cursor progress.
    fn committed(&self, _db: &ContextDb) {}
}

/// One replica's durable store. The writer is shared with the rest of mc.db;
/// a lazily opened, separate reader owns the snapshot cut.
pub struct SqliteStore {
    db: Arc<ContextDb>,
    reader: Option<Connection>,
    hook: Option<Box<dyn WinnerHook>>,
    fleet: Option<Box<ProjectEligibility>>,
    display_build: Option<String>,
    ineligible: RefCell<HashMap<String, [u8; 64]>>,
    write_checkpoint: Option<Box<WriteCheckpoint>>,
    busy: busy::Wait,
    committed_time: Cell<Option<CommittedWrite>>,
    #[cfg(test)]
    cut_before_commit: bool,
    #[cfg(test)]
    maximum_write: std::cell::Cell<Option<WriteSample>>,
    #[cfg(test)]
    timed_reads: std::cell::Cell<Option<std::time::Duration>>,
    #[cfg(test)]
    batch_rows: std::cell::Cell<Option<usize>>,
    #[cfg(test)]
    receive_work: Option<Duration>,
    #[cfg(test)]
    stop_after_chunks: std::cell::Cell<Option<usize>>,
    #[cfg(test)]
    incoming_sizes: std::cell::RefCell<Vec<usize>>,
}

type WriteCheckpoint = dyn Fn(CommittedWrite) -> Result<(), Unavailable> + Send;

#[derive(Clone, Copy)]
pub struct CommittedWrite {
    /// Time executing statements while holding the writer transaction.
    pub work: Duration,
    /// Time in SQLite's commit, including any disk or checkpoint latency.
    pub commit: Duration,
}

#[cfg(test)]
#[derive(Clone, Copy, Default)]
struct WriteSample {
    total: std::time::Duration,
    work: std::time::Duration,
}

impl SqliteStore {
    pub fn new(db: Arc<ContextDb>) -> Self {
        Self {
            db,
            reader: None,
            hook: None,
            fleet: None,
            display_build: None,
            ineligible: RefCell::default(),
            write_checkpoint: None,
            busy: busy::Wait::default(),
            committed_time: Cell::default(),
            #[cfg(test)]
            cut_before_commit: false,
            #[cfg(test)]
            maximum_write: Default::default(),
            #[cfg(test)]
            timed_reads: Default::default(),
            #[cfg(test)]
            batch_rows: Default::default(),
            #[cfg(test)]
            receive_work: None,
            #[cfg(test)]
            stop_after_chunks: Default::default(),
            #[cfg(test)]
            incoming_sizes: Default::default(),
        }
    }

    /// Install a projection for incoming updates. Local edits already come
    /// from the projection and do not call either hook method.
    pub fn with_winner_hook(mut self, hook: impl WinnerHook + 'static) -> Self {
        self.hook = Some(Box::new(hook));
        self
    }

    /// Identify the released program displaying the shared rows. A tool
    /// without a release version does not retry previously held projections.
    pub fn with_display_build(mut self, version: impl Into<String>) -> Self {
        self.display_build = Some(version.into());
        self
    }

    /// Try one short page of held winners that a different release could not
    /// display. Repeat until it returns zero.
    pub fn retry_undisplayed(&self, limit: usize) -> Result<usize, Unavailable> {
        display::retry(self, limit)
    }

    /// Pace a live writer after each bounded commit, including the commits
    /// inside a single inbound part. No transaction or shared connection lock
    /// is held here. An interruption leaves committed rows intact; the next
    /// attempt resumes from the progress recorded in SQLite.
    pub fn with_write_checkpoint(
        mut self,
        checkpoint: impl Fn(CommittedWrite) -> Result<(), Unavailable> + Send + 'static,
    ) -> Self {
        self.write_checkpoint = Some(Box::new(checkpoint));
        self
    }

    /// Interrupt a lock retry when the sharing owner stops. The callback
    /// runs with neither a connection lock nor a database transaction held.
    pub fn with_busy_pause(
        mut self,
        pause: impl Fn(Duration) -> Result<(), Unavailable> + Send + 'static,
    ) -> Self {
        self.busy.pause = Some(Box::new(pause));
        self
    }

    fn after_commit(&self) -> Result<(), Unavailable> {
        if let Some((checkpoint, elapsed)) = self
            .write_checkpoint
            .as_ref()
            .zip(self.committed_time.take())
        {
            checkpoint(elapsed)?;
        }
        Ok(())
    }

    /// Install the project membership lookup used both when freezing a body
    /// and immediately before offering a previously shared body to the hub.
    pub fn with_project_eligibility(
        mut self,
        fleet: impl Fn(&Connection, &str) -> rusqlite::Result<bool> + Send + Sync + 'static,
    ) -> Self {
        self.fleet = Some(Box::new(fleet));
        self.reset_export_eligibility();
        self
    }

    /// Forget pending versions passed over under the previous fleet policy.
    /// Call when membership can have changed, even if no private rows need revisiting.
    pub fn reset_export_eligibility(&self) {
        self.ineligible.borrow_mut().clear();
    }

    /// Drain one short batch of transactionally captured local edits.
    pub fn settle_local(&self, count: usize) -> Result<usize, Unavailable> {
        let settled = self.write(|tx| self.settle_tx(tx, count, &self.batch_budget()))?;
        let rows = settled.committed(&self.db);
        self.after_commit()?;
        Ok(rows)
    }

    fn batch_budget(&self) -> BatchBudget {
        let budget = BatchBudget::start();
        let budget = if self.write_checkpoint.is_some() {
            budget.with_time(Duration::from_millis(25))
        } else {
            budget
        };
        #[cfg(test)]
        let budget = budget.with_rows(self.batch_rows.get());
        budget
    }

    #[cfg(test)]
    pub(crate) fn set_batch_rows(&self, rows: usize) {
        self.batch_rows.set(Some(rows.max(1)));
    }

    #[cfg(test)]
    pub(crate) fn stop_after_chunks(&self, chunks: usize) {
        self.stop_after_chunks.set(Some(chunks));
    }

    fn settle_tx(
        &self,
        tx: &Transaction<'_>,
        count: usize,
        budget: &BatchBudget,
    ) -> rusqlite::Result<Settled> {
        shared_changes::settle_with_policy(
            tx,
            crate::memory_writes::now_ms(),
            || {
                tx.prepare_cached("SELECT random(), random(), random()")?
                    .query_row([], |r| {
                        Ok(Entropy {
                            actor: r.get::<_, i64>(0)? as u64,
                            last: r.get::<_, i64>(1)? as u64,
                            tie: r.get::<_, i64>(2)? as u64,
                        })
                    })
            },
            count.min(200),
            self.fleet.as_deref(),
            budget,
        )
    }

    /// Reconsider one page of private bodies without assigning new ranks.
    /// Pass the returned id as `after` on the next call until it returns None.
    pub fn reconsider_private(
        &self,
        after: Option<&str>,
        count: usize,
    ) -> Result<Option<String>, Unavailable> {
        if after.is_none() {
            self.reset_export_eligibility();
        }
        self.write(|tx| {
            let fence = seek("id", after);
            let sql = format!("SELECT id FROM shared_rows WHERE private_rank IS NOT NULL AND private_rank IS NOT oversize_rank AND {fence} ORDER BY id LIMIT ?2");
            let ids = tx.prepare_cached(&sql)?
                .query_map(params![after.unwrap_or(""), limit(count.min(200))], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let Some(last) = ids.last() else { return Ok(None) };
            let (_, change) = state_and_change(tx)?;
            let mut next = change;
            if let Some(hook) = &self.hook { hook.begin(tx)?; }
            for id in &ids {
                let before = get_row(tx, id)?;
                if let Some(version) = &before.private {
                    // A delete or removal has no owner of its own to authorize. Its
                    // previously shared body, if any, names its audience.
                    let placed = match version.content() {
                        mc_share::Content::Body { .. } => Some(version),
                        _ => before.shared.as_ref(),
                    };
                    let allowed = placed.is_some_and(|body| shared_changes::may_leave(tx, body, self.fleet.as_deref()))
                        && shared_changes::may_leave(tx, version, self.fleet.as_deref());
                    if allowed {
                        let mut row = before.clone();
                        row.merge(version.clone(), None);
                        next = write_row(tx, id, &before, &mut row, next)?;
                        if let Some(hook) = &self.hook {
                            hook.placement_changed(tx, version)?;
                        }
                    }
                }
            }
            if let Some(hook) = &self.hook {
                hook.finish(tx)?;
            }
            if next != change { records::save_change(tx, next)?; }
            Ok(Some(last.clone()))
        }).and_then(|last| {
            if let Some(hook) = self.hook.as_ref().filter(|_| last.is_some()) { hook.committed(&self.db); }
            self.after_commit()?;
            Ok(last)
        })
    }

    fn read<T>(
        &self,
        mut f: impl FnMut(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T, Unavailable> {
        #[cfg(test)]
        let start = self.timed_reads.get().map(|_| std::time::Instant::now());
        let result = self.busy.read(|| {
            self.db.with_connection(|conn| {
                let tx = match conn.transaction() {
                    Ok(tx) => tx,
                    Err(err) => return Ok(Err(err)),
                };
                match change_over::converting(&tx) {
                    Ok(false) => Ok(f(&tx)),
                    Ok(true) => Err(Unavailable),
                    Err(err) => Ok(Err(err)),
                }
            })
        });
        #[cfg(test)]
        if let Some(start) = start {
            self.timed_reads
                .set(self.timed_reads.get().map(|total| total + start.elapsed()));
        }
        result
    }

    fn write<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<T>,
    ) -> Result<T, Unavailable> {
        self.write_started(|tx, _| f(tx))
    }

    fn write_started<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>, Instant) -> rusqlite::Result<T>,
    ) -> Result<T, Unavailable> {
        let mut f = Some(f);
        self.busy.write(|| {
            self.db.with_connection(|conn| {
                #[allow(unused_mut)]
                let mut tx = match WriteBegin::Try.immediate(conn) {
                    Ok(tx) => tx,
                    Err(WriteBeginError::Busy(err)) => return Ok(Err(err)),
                    Err(WriteBeginError::Other(err)) => return Err(unavailable(err)),
                };
                let began = Instant::now();
                if change_over::converting(&tx).map_err(unavailable)? {
                    return Err(Unavailable);
                }
                let committed = self.write_checkpoint.as_ref().map(|_| began);
                #[cfg(test)]
                let start = self.maximum_write.get().map(|_| began);
                // Only a BUSY before BEGIN can replay this FnOnce. The writer
                // lock is ours now; do not replay hook activity after a failed commit.
                let value = f
                    .take()
                    .expect("only a failed BEGIN may repeat the attempt")(
                    &tx, began
                )
                .map_err(unavailable)?;
                #[cfg(test)]
                if self.cut_before_commit {
                    // Leave the transaction open for the test to close the actual
                    // database connection, rather than asking rusqlite to roll back.
                    tx.set_drop_behavior(rusqlite::DropBehavior::Ignore);
                    return Err(Unavailable);
                }
                #[cfg(test)]
                let work = start.map(|start| start.elapsed());
                let committed = committed.map(|start| (start.elapsed(), Instant::now()));
                tx.commit().map_err(unavailable)?;
                self.committed_time
                    .set(committed.map(|(work, begin_commit)| CommittedWrite {
                        work,
                        commit: begin_commit.elapsed(),
                    }));
                #[cfg(test)]
                if let Some((start, work)) = start.zip(work) {
                    let total = start.elapsed();
                    self.maximum_write
                        .set(self.maximum_write.get().map(|previous| {
                            if total > previous.total {
                                WriteSample { total, work }
                            } else {
                                previous
                            }
                        }));
                }
                Ok(Ok(value))
            })
        })
    }

    fn open_reader(&mut self) -> Result<(), Unavailable> {
        if self.reader.is_none() {
            self.reader = Some(ContextDb::diagnostics_reader(&self.db.path).map_err(|reason| {
                tracing::warn!(%reason, "ck-mc: shared memories: could not open the snapshot reader");
                Unavailable
            })?);
        }
        Ok(())
    }
}

fn unavailable(error: rusqlite::Error) -> Unavailable {
    // Error payloads can embed SQL or decoded column values. Only report
    // the SQLite code or the type of adapter failure, never the payload.
    use rusqlite::{Error, ErrorCode};
    match error {
        Error::SqliteFailure(code, _)
            if matches!(
                code.code,
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked
            ) =>
        {
            tracing::debug!(
                code = code.extended_code,
                "ck-mc: shared memories: the database is busy"
            );
        }
        Error::SqliteFailure(code, _) => {
            tracing::warn!(reason = %code, code = code.extended_code, "ck-mc: shared memories: SQLite refused a store operation");
        }
        other => {
            let reason = match other {
                Error::FromSqlConversionFailure(..) => "could not decode a value",
                Error::ToSqlConversionFailure(_) => "could not encode a value",
                Error::InvalidQuery => "invalid store record or query",
                Error::QueryReturnedNoRows => "a required record was missing",
                _ => "invalid SQLite adapter input or output",
            };
            tracing::warn!(reason, "ck-mc: shared memories: the store operation failed");
        }
    }
    Unavailable
}

// SQLite INTEGER is signed. Flipping the sign bit preserves unsigned order
// for stream numbers, key epochs and the change counter, including u64::MAX.
fn ordered(value: u64) -> i64 {
    (value ^ (1 << 63)) as i64
}

fn unsigned(value: i64) -> u64 {
    value as u64 ^ (1 << 63)
}

fn limit(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn size(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<usize> {
    let value = row.get(index)?;
    usize::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
}

pub(super) const STATE: &str = "SELECT body, change_counter FROM shared_state WHERE singleton = 1";
const PENDING: &str = "shared_rank IS NOT NULL AND credit_number IS NULL AND credit_file IS NULL";
// Otherwise SQLite can prefer the exportable index and scan every credited
// version to prove that there is nothing to send.
const PENDING_INDEX: &str = "shared_rows INDEXED BY shared_rows_pending";
const PENDING_BODY: &str =
    "SELECT shared_rank, shared_body, received_rank IS shared_rank FROM shared_rows WHERE id = ?1";
const OPAQUE_PENDING: &str = "opened = 0 AND credit_number IS NULL AND credit_file IS NULL";
const OPENED_FILE: &str =
    "SELECT EXISTS(SELECT 1 FROM shared_carried WHERE opened = 1 AND credit_file = ?1)";

impl Store for SqliteStore {
    type ReadSnapshot<'a> = SqliteSnapshot<'a>;

    fn commit_local(
        &mut self,
        expected: Option<Rank>,
        version: Version,
        may_leave: bool,
    ) -> Result<bool, Unavailable> {
        let committed = self.write(|tx| {
            let id = version.id().to_owned();
            let before = get_row(tx, &id)?;
            if expected != before.winner().map(Version::rank) {
                return Ok(false);
            }
            let mut row = before.clone();
            row.local(version, may_leave);
            let (_, change) = state_and_change(tx)?;
            let next = write_row(tx, &id, &before, &mut row, change)?;
            if next != change {
                records::save_change(tx, next)?;
            }
            Ok(true)
        })?;
        self.after_commit()?;
        Ok(committed)
    }

    fn state(&mut self) -> Result<State, Unavailable> {
        self.read(|conn| Ok(state_and_change(conn)?.0))
    }

    fn pending(&mut self, count: usize) -> Result<Vec<Version>, Unavailable> {
        self.pending_versions(count)
    }

    fn has_pending(&mut self) -> Result<bool, Unavailable> {
        self.read(|conn| {
            let sql = format!("SELECT EXISTS(SELECT 1 FROM {PENDING_INDEX} WHERE {PENDING})");
            conn.prepare_cached(&sql)?.query_row([], |r| r.get(0))
        })
        .and_then(|pending| {
            if pending {
                self.pending_versions(1).map(|rows| !rows.is_empty())
            } else {
                Ok(false)
            }
        })
    }

    fn next_carried(&mut self) -> Result<Option<RememberedMessage>, Unavailable> {
        self.read(|conn| {
            let sql = format!("SELECT {CARRIED_COLUMNS} FROM shared_carried WHERE {OPAQUE_PENDING} ORDER BY digest LIMIT 1");
            conn.prepare_cached(&sql)?.query_row([], carried).optional()
        })
    }

    fn opened(&mut self, digest: &str) -> Result<bool, Unavailable> {
        self.read(|conn| records::opened(conn, digest))
    }

    fn file_has_opened(&mut self, file: &str) -> Result<bool, Unavailable> {
        self.read(|conn| {
            conn.prepare_cached(OPENED_FILE)?
                .query_row([file], |r| r.get(0))
        })
    }

    fn unopened(
        &mut self,
        after: Option<&str>,
        count: usize,
    ) -> Result<Vec<(String, RememberedMessage)>, Unavailable> {
        self.read(|conn| {
            let fence = seek("digest", after);
            let sql = format!("SELECT {CARRIED_COLUMNS}, digest FROM shared_carried WHERE opened = 0 AND {fence} ORDER BY digest LIMIT ?2");
            conn.prepare_cached(&sql)?.query_map(params![after.unwrap_or(""), limit(count)], |r| {
                Ok((r.get(8)?, carried(r)?))
            })?.collect()
        })
    }

    fn carried_ids(
        &mut self,
        after: Option<&str>,
        count: usize,
    ) -> Result<Vec<String>, Unavailable> {
        self.read(|conn| ids(conn, "shared_carried", "digest", after, count))
    }

    fn carried_totals(&mut self) -> Result<CarriedTotals, Unavailable> {
        self.read(|conn| {
            conn.prepare_cached(
                "SELECT count(*), coalesce(sum(length(body)), 0), min(since) FROM shared_carried WHERE opened = 0",
            )?.query_row([], |r| Ok(CarriedTotals { count: size(r, 0)?, bytes: size(r, 1)?, oldest: r.get(2)? }))
        })
    }

    fn mailbox_log(
        &mut self,
        first: u64,
        at: u64,
        retain: usize,
    ) -> Result<MailboxLog, Unavailable> {
        self.read(|conn| log::read(conn, first, at, retain))
    }

    fn private_count(&mut self) -> Result<usize, Unavailable> {
        self.read(|conn| {
            conn.prepare_cached("SELECT count(*) FROM shared_rows WHERE private_rank IS NOT NULL")?
                .query_row([], |r| size(r, 0))
        })
    }

    fn row_ids(&mut self, after: Option<&str>, count: usize) -> Result<Vec<String>, Unavailable> {
        self.read(|conn| ids(conn, "shared_rows", "id", after, count))
    }

    fn snapshot(&mut self) -> Result<SqliteSnapshot<'_>, Unavailable> {
        if self.read(shared_changes::has_notes)? {
            self.settle_local(200)?;
        }
        self.open_reader()?;
        SqliteSnapshot::new(
            self.reader.as_ref().expect("reader initialized"),
            self.fleet.as_deref(),
            &self.busy,
        )
    }

    fn apply(&mut self, mut update: Update) -> Result<(), Unavailable> {
        if let Some(incoming) = incoming::Incoming::take(&mut update) {
            self.open_reader()?;
            return incoming.run(self, self.hook.as_deref(), update);
        }
        let (applied, settled) = self.write(|tx| {
            let settled = self.settle_tx(tx, 200, &self.batch_budget())?;
            if shared_changes::has_notes(tx)? {
                // Commit the bounded settling batch, but do not compare a
                // remote version before all preceding local edits are known.
                return Ok((false, settled));
            }
            apply(tx, self.hook.as_deref(), update)?;
            Ok((true, settled))
        })?;
        settled.committed(&self.db);
        if !applied {
            self.after_commit()?;
            return Err(Unavailable);
        }
        if let Some(hook) = &self.hook {
            hook.committed(&self.db);
        }
        self.after_commit()
    }
}

impl SqliteStore {
    fn pending_versions(&self, count: usize) -> Result<Vec<Version>, Unavailable> {
        let (versions, damaged) = self.sound_pending(count)?;
        if damaged.is_empty() {
            return Ok(versions);
        }
        // Build what can be built from the tables. What can't is passed over
        // by its rank from now on, like a row that may not leave.
        self.write(|tx| {
            let (_, before) = state_and_change(tx)?;
            let mut change = before;
            for (id, _) in &damaged {
                records::mended_row(tx, id, &mut change)?;
            }
            if change != before {
                records::save_change(tx, change)?;
            }
            Ok(())
        })?;
        self.after_commit()?;
        self.ineligible.borrow_mut().extend(damaged);
        self.sound_pending(count).map(|(versions, _)| versions)
    }

    /// Versions to send, and the damaged ones met on the way with the rank
    /// they are stored under.
    fn sound_pending(&self, count: usize) -> Result<(Vec<Version>, Vec<RankedId>), Unavailable> {
        self.read(|tx| {
            let policy = shared_changes::installed(tx)?;
            let sql =
                format!("SELECT id, shared_rank FROM {PENDING_INDEX} WHERE {PENDING} ORDER BY id");
            let mut statement = tx.prepare_cached(&sql)?;
            let mut rows = statement.query([])?;
            let mut body = tx.prepare_cached(PENDING_BODY)?;
            let mut ineligible = self.ineligible.borrow_mut();
            let (mut versions, mut damaged) = (Vec::new(), Vec::new());
            while versions.len() < count {
                let Some(row) = rows.next()? else { break };
                let id = row
                    .get_ref(0)?
                    .as_str()
                    .map_err(|_| rusqlite::Error::InvalidQuery)?;
                // A rank of another length is damaged. No sound one is zero.
                let rank: [u8; 64] = row.get(1).unwrap_or([0; 64]);
                if ineligible.get(id) == Some(&rank) {
                    continue;
                }
                match self.eligible_pending(tx, &mut body, id, policy)? {
                    Pending::Sendable(version) => {
                        ineligible.remove(id);
                        versions.push(version);
                    }
                    Pending::Held => {
                        ineligible.insert(id.to_owned(), rank);
                    }
                    Pending::Damaged => damaged.push((id.to_owned(), rank)),
                }
            }
            Ok((versions, damaged))
        })
    }

    fn eligible_pending(
        &self,
        conn: &Connection,
        body: &mut rusqlite::Statement<'_>,
        id: &str,
        policy: bool,
    ) -> rusqlite::Result<Pending> {
        let (version, received) = body.query_row([id], |r| {
            Ok((records::sound_version(r, id, 0, 1)?, r.get(2)?))
        })?;
        let Some((version, _)) = version else {
            return Ok(Pending::Damaged);
        };
        Ok(
            if !policy
                || shared_changes::may_export(conn, &version, self.fleet.as_deref(), received)
            {
                Pending::Sendable(version)
            } else {
                Pending::Held
            },
        )
    }
}

type RankedId = (String, [u8; 64]);

enum Pending {
    Sendable(Version),
    /// It may not leave this computer now.
    Held,
    Damaged,
}

fn seek(column: &str, after: Option<&str>) -> String {
    // The empty string is the lowest text key, but it is a valid id.
    let operator = if after.is_some() { ">" } else { ">=" };
    format!("{column} {operator} ?1")
}

fn ids(
    conn: &Connection,
    table: &str,
    column: &str,
    after: Option<&str>,
    count: usize,
) -> rusqlite::Result<Vec<String>> {
    let fence = seek(column, after);
    let sql = format!("SELECT {column} FROM {table} WHERE {fence} ORDER BY {column} LIMIT ?2");
    conn.prepare_cached(&sql)?
        .query_map(params![after.unwrap_or(""), limit(count)], |r| r.get(0))?
        .collect()
}

fn reconcile(
    conn: &Connection,
    table: &str,
    key: &str,
    ids: Vec<String>,
    file: &str,
    at: u64,
    new_line: bool,
) -> rusqlite::Result<()> {
    let sql = format!(
        "UPDATE {table} SET credit_file = NULL, credit_number = NULL WHERE {key} = ?1
         AND ((credit_file IS NOT NULL AND credit_file <> ?2)
              OR (credit_number IS NOT NULL AND (?4 OR credit_number <= ?3)))"
    );
    let mut statement = conn.prepare_cached(&sql)?;
    for id in ids {
        statement.execute(params![id, file, ordered(at), new_line])?;
    }
    Ok(())
}

fn apply(
    tx: &Transaction<'_>,
    hook: Option<&dyn WinnerHook>,
    update: Update,
) -> rusqlite::Result<()> {
    let mut placement = None;
    match update {
        Update::State(state) => save_state(tx, &state, state_and_change(tx)?.1)?,
        Update::Rewind(state) => {
            log::clear(tx)?;
            save_state(tx, &state, state_and_change(tx)?.1)?;
        }
        Update::PruneLog(first) => log::prune(tx, first)?,
        Update::Read {
            position,
            entry,
            digest,
            versions,
            carried,
            broken,
        } => {
            debug_assert!(
                versions.is_empty(),
                "the chunk runner owns incoming versions"
            );
            let (mut state, change) = state_and_change(tx)?;
            if let Some(entry) = carried {
                remember_carried(tx, entry)?;
            } else {
                tx.prepare_cached(
                    "UPDATE shared_carried SET opened = 1,
                         credit_number = CASE WHEN credit_file IS NULL THEN ?2 END WHERE digest = ?1",
                )?.execute(params![digest, ordered(position.number)])?;
                settle(tx, &digest)?;
            }
            log::insert(tx, position.number, entry)?;
            state.position = position;
            state.broken_message |= broken;
            save_state(tx, &state, change)?;
        }
        Update::Merge {
            versions, carried, ..
        } => {
            debug_assert!(
                versions.is_empty(),
                "the chunk runner owns incoming versions"
            );
            for entry in carried {
                remember_carried(tx, entry)?;
            }
        }
        Update::Reconcile {
            ids,
            carried,
            file,
            at,
            new_line,
        } => {
            reconcile(tx, "shared_rows", "id", ids, &file, at, new_line)?;
            reconcile(tx, "shared_carried", "digest", carried, &file, at, new_line)?;
        }
        Update::ConfirmSettled(digests) => {
            let mut statement =
                tx.prepare_cached("DELETE FROM shared_carried WHERE digest = ?1")?;
            for digest in digests {
                statement.execute([digest])?;
            }
        }
        Update::CreditSnapshot { ids, change, file } => {
            let mut statement = tx.prepare_cached(
                "UPDATE shared_rows SET credit_file = ?2, credit_number = NULL
                 WHERE id = ?1 AND shared_rank IS NOT NULL AND changed <= ?3",
            )?;
            for id in ids {
                statement.execute(params![id, file, ordered(change)])?;
            }
        }
        Update::CreditCarried { digests, file } => {
            let mut statement = tx.prepare_cached(
                "UPDATE shared_carried SET credit_file = ?2, credit_number = NULL WHERE digest = ?1",
            )?;
            for digest in digests {
                statement.execute(params![digest, file])?;
            }
        }
        Update::HoldOversize { id, rank } => {
            let before = get_row(tx, &id)?;
            let mut row = before.clone();
            if row.hold_oversize(rank) {
                placement = row.winner().cloned();
                let change = write_row(tx, &id, &before, &mut row, state_and_change(tx)?.1)?;
                records::save_change(tx, change)?;
                if tx.prepare_cached("UPDATE shared_rows SET oversize_rank = ?2 WHERE id = ?1 AND oversize_rank IS NOT ?2")?
                    .execute(params![id, rank.to_sortable()])? != 0 {
                    tracing::warn!(global_id = id, "ck-mc: shared memories: sealed version exceeds the message limit; keeping it private");
                }
            }
        }
    }
    if let Some(hook) = hook {
        hook.begin(tx)?;
        if let Some(version) = &placement {
            hook.placement_changed(tx, version)?;
        }
        hook.finish(tx)?;
    }
    Ok(())
}
