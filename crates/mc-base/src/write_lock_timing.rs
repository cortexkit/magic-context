//! Time SQLite writes without counting a previous writer or the WAL checkpoint.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusqlite::{hooks::Wal, Connection, TransactionBehavior};

pub struct Timing {
    pub held: Duration,
    pub commit: Duration,
    #[cfg(any(test, feature = "test-support", feature = "context-db-timing"))]
    pub search_sample: Option<crate::search_write_timing::Elapsed>,
}

/// Own an immediate transaction for one write. `commit` includes any automatic
/// checkpoint I/O; `held` ends when SQLite releases the writer lock.
pub fn immediate<T>(
    conn: &mut Connection,
    write: impl FnOnce(&Connection) -> rusqlite::Result<T>,
) -> rusqlite::Result<(T, Timing)> {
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
        write: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<(T, Timing)> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // A busy writer's wait is not time spent owning the lock.
        let began = Instant::now();
        #[cfg(any(test, feature = "test-support", feature = "context-db-timing"))]
        let search_clock = crate::search_write_timing::Clock::start();
        let result = write(&tx)?;
        let committing = Instant::now();
        tx.commit()?;
        let returned = Instant::now();
        #[cfg(any(test, feature = "test-support", feature = "context-db-timing"))]
        let search_sample = search_clock.map(crate::search_write_timing::Clock::stop);
        // A no-op COMMIT or rollback-journal commit has no WAL callback.
        let released = self.released.lock().expect("WAL timestamp").take();
        Ok((
            result,
            Timing {
                held: released.unwrap_or(returned).duration_since(began),
                commit: returned.duration_since(committing),
                #[cfg(any(test, feature = "test-support", feature = "context-db-timing"))]
                search_sample,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn store(wal: bool) -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let conn = Connection::open(dir.path().join("context.db")).unwrap();
        if wal {
            conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")
                .unwrap();
        }
        conn.execute_batch("CREATE TABLE facts(id INTEGER PRIMARY KEY, owner TEXT); PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
        (dir, conn)
    }

    fn threshold(conn: &Connection) -> i32 {
        conn.pragma_query_one(None, "wal_autocheckpoint").unwrap()
    }

    fn frames(conn: &Connection) -> (i32, i32) {
        conn.query_row("PRAGMA main.wal_checkpoint(NOOP)", [], |row| {
            Ok((row.get(1)?, row.get(2)?))
        })
        .unwrap()
    }

    #[test]
    fn keeps_the_automatic_checkpoint_threshold_and_preserves_a_disabled_policy() {
        let (_dir, mut conn) = store(true);
        for setting in [1, 0, 37] {
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
            conn.pragma_update(None, "wal_autocheckpoint", setting)
                .unwrap();
            immediate(&mut conn, |tx| {
                tx.execute("INSERT INTO facts(owner) VALUES ('old')", [])
            })
            .unwrap();
            let (log, copied) = frames(&conn);
            assert!(log > 0 && log < 37);
            assert_eq!(copied, if setting == 1 { log } else { 0 });
            assert_eq!(threshold(&conn), setting);
        }
    }

    #[test]
    fn restores_after_a_write_error_or_unwind() {
        use std::panic::{catch_unwind, AssertUnwindSafe};

        let (_dir, mut conn) = store(true);
        conn.pragma_update(None, "wal_autocheckpoint", 37).unwrap();
        let write = |tx: &Connection| tx.execute("INSERT INTO facts(owner) VALUES ('old')", []);
        let result = immediate(&mut conn, |tx| {
            write(tx)?;
            Err::<(), _>(rusqlite::Error::InvalidQuery)
        });
        assert!(matches!(result, Err(rusqlite::Error::InvalidQuery)));
        assert_eq!(threshold(&conn), 37);
        let panic = catch_unwind(AssertUnwindSafe(|| {
            immediate(&mut conn, |tx| -> rusqlite::Result<()> {
                write(tx)?;
                panic!("interrupted write");
            })
        }));
        assert!(panic.is_err());
        assert_eq!(threshold(&conn), 37);
        assert!(conn.is_autocommit());
        assert_eq!(
            conn.query_row("SELECT count(*) FROM facts", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn measures_commit_return_when_there_is_no_callback() {
        let (_dir, mut wal) = store(true);
        let (answer, noop) = immediate(&mut wal, |_| Ok(42)).unwrap();
        assert_eq!(answer, 42);
        assert!(noop.held >= noop.commit);
        assert_eq!(frames(&wal), (0, 0));
        let (_dir, mut rollback) = store(false);
        let (answer, write) = immediate(&mut rollback, |tx| {
            tx.execute("INSERT INTO facts(owner) VALUES ('new')", [])
        })
        .unwrap();
        assert_eq!(answer, 1);
        assert!(write.held >= write.commit);
        assert_eq!(frames(&rollback), (-1, -1));
    }
}
