use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusqlite::{hooks::Wal, Connection, TransactionBehavior};

const SLOW: Duration = Duration::from_millis(100);
const FAST: Duration = Duration::from_millis(25);

#[derive(Debug, Default)]
pub(super) struct Work {
    pub tables: Vec<String>,
    pub source_rows: usize,
    pub dependent_and_auxiliary_row_changes: u64,
}

impl Work {
    pub fn new(tables: Vec<String>, source_rows: usize, changes: u64) -> Self {
        Self {
            tables,
            source_rows,
            dependent_and_auxiliary_row_changes: changes.saturating_sub(source_rows as u64),
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct Transaction {
    pub elapsed: Duration,
    commit: Duration,
    pub work: Work,
}

pub(super) fn measured<T>(
    clock: impl Fn() -> Instant,
    write: impl FnOnce() -> rusqlite::Result<(T, Work)>,
) -> rusqlite::Result<(T, Transaction)> {
    let started = clock();
    let (result, work) = write()?;
    Ok((
        result,
        Transaction {
            elapsed: clock().duration_since(started),
            commit: Duration::ZERO,
            work,
        },
    ))
}

pub(super) fn join_write<T>(
    conn: &mut Connection,
    write: impl FnOnce(&Connection) -> rusqlite::Result<(T, Work)>,
) -> rusqlite::Result<(T, Transaction)> {
    let mut hook = ReleaseHook::install(conn)?;
    let result = hook.write(write);
    let restored = hook.restore();
    let batch = result?;
    restored?;
    Ok(batch)
}

struct ReleaseHook<'a> {
    conn: &'a mut Connection,
    previous: i32,
    released: Arc<Mutex<Option<Instant>>>,
    restored: bool,
}

impl<'a> ReleaseHook<'a> {
    fn install(conn: &'a mut Connection) -> rusqlite::Result<Self> {
        let previous: i32 = conn.pragma_query_one(None, "wal_autocheckpoint")?;
        let released = Arc::new(Mutex::new(None));
        let stamp = Arc::clone(&released);
        conn.wal_hook(Some(move |wal: &mut Wal, frames| {
            // SQLite calls the WAL hook after giving up the writer lock.
            // Keep its usual PASSIVE checkpoint at the same threshold, but
            // time the lock before unrelated checkpoint I/O can delay COMMIT.
            *stamp.lock().expect("WAL timestamp") = Some(Instant::now());
            if previous > 0 && frames >= previous {
                // Like SQLite's auto-checkpoint, don't report an already
                // successful commit as a failed write if the checkpoint fails.
                let _ = wal.checkpoint();
            }
            Ok(())
        }))?;
        Ok(Self {
            conn,
            previous,
            released,
            restored: false,
        })
    }

    fn write<T>(
        &mut self,
        write: impl FnOnce(&Connection) -> rusqlite::Result<(T, Work)>,
    ) -> rusqlite::Result<(T, Transaction)> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // A busy writer's wait is not time spent owning the lock.
        let began = Instant::now();
        let (result, work) = write(&tx)?;
        let committing = Instant::now();
        tx.commit()?;
        let returned = Instant::now();
        // A no-op COMMIT or rollback-journal commit has no WAL callback.
        let released = self.released.lock().expect("WAL timestamp").take();
        Ok((
            result,
            Transaction {
                elapsed: released.unwrap_or(returned).duration_since(began),
                commit: returned.duration_since(committing),
                work,
            },
        ))
    }

    fn restore(&mut self) -> rusqlite::Result<()> {
        // Drop the callback's capture as well as replacing SQLite's hook.
        let removed = self.conn.wal_hook(None::<fn(&mut Wal, i32) -> _>);
        self.conn
            .pragma_update(None, "wal_autocheckpoint", self.previous)?;
        self.restored = true;
        removed
    }
}

impl Drop for ReleaseHook<'_> {
    fn drop(&mut self) {
        if !self.restored {
            let _ = self.restore();
        }
    }
}

pub(super) struct Pace {
    limit: usize,
    pub longest: Transaction,
    pub longest_commit: Duration,
    pub over_100_ms: usize,
    warned: bool,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            limit: super::pool::BATCH,
            longest: Transaction::default(),
            longest_commit: Duration::ZERO,
            over_100_ms: 0,
            warned: false,
        }
    }
}

impl Pace {
    pub fn limit(&self) -> usize {
        self.limit
    }

    pub fn observe(&mut self, transaction: Transaction) {
        self.longest_commit = self.longest_commit.max(transaction.commit);
        let elapsed = transaction.elapsed;
        if elapsed > SLOW {
            self.over_100_ms += 1;
            self.limit = (self.limit / 2).max(1);
            if transaction.work.source_rows == 1 && !self.warned {
                self.warned = true;
                tracing::warn!(tables = ?transaction.work.tables, elapsed_ms = elapsed.as_millis(),
                    "ck-mc: moving one source row exceeded the write budget");
            }
        } else if elapsed < FAST {
            self.limit = (self.limit * 2).min(super::pool::BATCH);
        }
        if self.longest.elapsed < elapsed {
            self.longest = transaction;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slow_commit_does_not_shrink_a_batch_with_a_short_write_lock_hold() {
        let mut pace = Pace::default();
        let commit = Duration::from_millis(200);
        let elapsed = Duration::from_millis(12);
        pace.observe(Transaction {
            elapsed,
            commit,
            work: Work::default(),
        });
        assert_eq!(pace.limit(), super::super::pool::BATCH);
        assert_eq!(pace.over_100_ms, 0);
        assert_eq!(pace.longest.elapsed, elapsed);
        assert_eq!(pace.longest_commit, commit);
    }

    #[test]
    fn join_write_keeps_the_automatic_checkpoint_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = Connection::open(dir.path().join("context.db")).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
             CREATE TABLE facts(id INTEGER PRIMARY KEY, owner TEXT);
             PRAGMA wal_checkpoint(TRUNCATE); PRAGMA wal_autocheckpoint=1;",
        )
        .unwrap();
        join_write(&mut conn, |tx| {
            tx.execute("INSERT INTO facts(owner) VALUES ('old')", [])?;
            Ok(((), Work::default()))
        })
        .unwrap();
        let (log, copied): (i32, i32) = conn
            .query_row("PRAGMA main.wal_checkpoint(NOOP)", [], |row| {
                Ok((row.get(1)?, row.get(2)?))
            })
            .unwrap();
        assert!(log > 0);
        assert_eq!(copied, log);
        assert_eq!(
            conn.pragma_query_one::<i32>(None, "wal_autocheckpoint")
                .unwrap(),
            1
        );
    }

    #[test]
    fn measured_slow_batches_shrink_to_one_and_fast_batches_regrow_to_the_cap() {
        let mut pace = Pace::default();
        let tick = std::cell::Cell::new(Instant::now());
        for (elapsed_ms, expected) in [
            (100, 100),
            (101, 50),
            (25, 50),
            (110, 25),
            (120, 12),
            (101, 6),
            (101, 3),
            (101, 1),
            (101, 1),
            (24, 2),
            (24, 4),
            (24, 8),
            (24, 16),
            (24, 32),
            (24, 64),
            (24, 100),
            (24, 100),
        ] {
            let (_, transaction) = measured(
                || tick.get(),
                || {
                    tick.set(tick.get() + Duration::from_millis(elapsed_ms));
                    Ok(((), Work::default()))
                },
            )
            .unwrap();
            pace.observe(transaction);
            assert_eq!(pace.limit(), expected);
        }
        assert_eq!(pace.over_100_ms, 7);
        assert_eq!(pace.longest.elapsed, Duration::from_millis(120));
    }
}
