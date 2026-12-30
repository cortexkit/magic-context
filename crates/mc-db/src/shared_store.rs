//! SQLite implementation of the small hub's local store.

mod log;
mod records;
mod snapshot;

#[cfg(test)]
mod tests;

use std::{collections::BTreeMap, sync::Arc};

use mc_share::{
    store::{
        CarriedTotals, Credit, MailboxLog, RememberedMessage, State, Store, Unavailable, Update,
    },
    Rank, Version,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction};

use crate::context_db::{ContextDb, WriteBegin, WriteBeginError};

use self::records::{
    carried, get_row, remember_carried, save_state, settle, state_and_change, write_row,
    CARRIED_COLUMNS,
};
pub use self::snapshot::SqliteSnapshot;

/// Projection of changed winners into local tables. Each id whose visible
/// winner differs gets one call, from its pre-transaction winner to its final
/// winner (including a private overlay). Calls run in id order after all rows
/// have been written, followed by `finish`. A refusal rolls back the update
/// and all changes the hook made through the supplied transaction.
pub trait WinnerHook: Send + Sync {
    fn changed(
        &self,
        tx: &Transaction<'_>,
        old: Option<&Version>,
        new: Option<&Version>,
    ) -> rusqlite::Result<()>;

    /// Finish work that needs the completed batch, before the commit.
    fn finish(&self, tx: &Transaction<'_>) -> rusqlite::Result<()>;
}

/// One replica's durable store. The writer is shared with the rest of mc.db;
/// a lazily opened, separate reader owns the snapshot cut.
pub struct SqliteStore {
    db: Arc<ContextDb>,
    reader: Option<Connection>,
    hook: Option<Box<dyn WinnerHook>>,
    #[cfg(test)]
    cut_before_commit: bool,
    #[cfg(test)]
    maximum_write: std::cell::Cell<Option<WriteSample>>,
    #[cfg(test)]
    timed_reads: std::cell::Cell<Option<std::time::Duration>>,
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
            #[cfg(test)]
            cut_before_commit: false,
            #[cfg(test)]
            maximum_write: Default::default(),
            #[cfg(test)]
            timed_reads: Default::default(),
        }
    }

    /// Install a projection for incoming updates. Local edits already come
    /// from the projection and do not call either hook method.
    pub fn with_winner_hook(mut self, hook: impl WinnerHook + 'static) -> Self {
        self.hook = Some(Box::new(hook));
        self
    }

    fn read<T>(
        &self,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T, Unavailable> {
        #[cfg(test)]
        let start = self.timed_reads.get().map(|_| std::time::Instant::now());
        let result = self
            .db
            .with_connection(|conn| f(conn).map_err(|_| Unavailable));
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
        self.db.with_connection(|conn| {
            #[allow(unused_mut)]
            let mut tx = WriteBegin::Try.immediate(conn).map_err(|err| match err {
                WriteBeginError::Busy(_) | WriteBeginError::Other(_) => Unavailable,
            })?;
            #[cfg(test)]
            let start = self.maximum_write.get().map(|_| std::time::Instant::now());
            let value = f(&tx).map_err(|_| Unavailable)?;
            #[cfg(test)]
            if self.cut_before_commit {
                // Leave the transaction open for the test to close the actual
                // database connection, rather than asking rusqlite to roll back.
                tx.set_drop_behavior(rusqlite::DropBehavior::Ignore);
                return Err(Unavailable);
            }
            #[cfg(test)]
            let work = start.map(|start| start.elapsed());
            tx.commit().map_err(|_| Unavailable)?;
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
            Ok(value)
        })
    }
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
        self.write(|tx| {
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
        })
    }

    fn state(&mut self) -> Result<State, Unavailable> {
        self.read(|conn| Ok(state_and_change(conn)?.0))
    }

    fn pending(&mut self, count: usize) -> Result<Vec<Version>, Unavailable> {
        self.read(|conn| {
            let sql = format!(
                "SELECT shared_body FROM {PENDING_INDEX} WHERE {PENDING} ORDER BY id LIMIT ?1"
            );
            conn.prepare_cached(&sql)?
                .query_map([limit(count)], |r| {
                    records::version(records::blob(r, 0)?).map(|v| v.0)
                })?
                .collect()
        })
    }

    fn has_pending(&mut self) -> Result<bool, Unavailable> {
        self.read(|conn| {
            let sql = format!("SELECT EXISTS(SELECT 1 FROM {PENDING_INDEX} WHERE {PENDING})");
            conn.prepare_cached(&sql)?.query_row([], |r| r.get(0))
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
        self.read(|conn| {
            // The aggregate and the retention boundary must see the same log.
            let tx = conn.unchecked_transaction()?;
            log::read(&tx, first, at, retain)
        })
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
        if self.reader.is_none() {
            self.reader =
                Some(ContextDb::diagnostics_reader(&self.db.path).map_err(|_| Unavailable)?);
        }
        SqliteSnapshot::new(self.reader.as_mut().expect("reader initialized"))
    }

    fn apply(&mut self, update: Update) -> Result<(), Unavailable> {
        self.write(|tx| apply(tx, self.hook.as_deref(), update))
    }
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

type WinnerChanges = BTreeMap<String, (Option<Version>, Option<Version>)>;

fn merge(
    tx: &Transaction<'_>,
    mut winners: Option<&mut WinnerChanges>,
    source: Option<Credit>,
    versions: Vec<Version>,
    carried: impl IntoIterator<Item = RememberedMessage>,
    mut change: u64,
) -> rusqlite::Result<u64> {
    for version in versions {
        let id = version.id().to_owned();
        let before = get_row(tx, &id)?;
        let mut row = before.clone();
        row.merge(version, source.clone());
        change = write_row(tx, &id, &before, &mut row, change)?;
        if let Some(changes) = &mut winners {
            if before.winner() != row.winner() {
                let (_, final_winner) = changes
                    .entry(id)
                    .or_insert_with(|| (before.winner().cloned(), None));
                *final_winner = row.winner().cloned();
            }
        }
    }
    for entry in carried {
        remember_carried(tx, entry)?;
    }
    Ok(change)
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
    let mut winners = hook.map(|_| WinnerChanges::new());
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
            let (mut state, change) = state_and_change(tx)?;
            if carried.is_none() {
                tx.prepare_cached(
                    "UPDATE shared_carried SET opened = 1,
                         credit_number = CASE WHEN credit_file IS NULL THEN ?2 END WHERE digest = ?1",
                )?.execute(params![digest, ordered(position.number)])?;
                settle(tx, &digest)?;
            }
            let change = merge(
                tx,
                winners.as_mut(),
                Some(Credit::Message(position.number)),
                versions,
                carried,
                change,
            )?;
            log::insert(tx, position.number, entry)?;
            state.position = position;
            state.broken_message |= broken;
            save_state(tx, &state, change)?;
        }
        Update::Merge {
            source,
            versions,
            carried,
        } => {
            let (_, change) = state_and_change(tx)?;
            let next = merge(tx, winners.as_mut(), source, versions, carried, change)?;
            if next != change {
                records::save_change(tx, next)?;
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
    }
    if let Some((hook, changes)) = hook.zip(winners) {
        for (_, (old, new)) in changes {
            if old != new {
                hook.changed(tx, old.as_ref(), new.as_ref())?;
            }
        }
        hook.finish(tx)?;
    }
    Ok(())
}
