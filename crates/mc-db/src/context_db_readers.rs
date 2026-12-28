//! Read-only connections for searches.
//!
//! A `ctx_search` can read for a second or more on a large store. On the
//! shared connection that would hold up every other call that needs the
//! store: a `ctx_memory` of another session, a Setup, upkeep. Searches and
//! the automatic memory hint therefore read on read-only connections of
//! their own, a few at most, so searches of different sessions also run
//! side by side. Writes, including a search's retrieval counts, stay on the
//! shared connection.
//!
//! In WAL mode a reader never blocks a writer, and a read transaction sees
//! the newest commit at the moment it starts. Each leased reader takes its
//! own snapshot, and an idle connection keeps none open. A search's readers
//! see everything committed by its session's earlier calls, which finished
//! before the search started.

use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OpenFlags};

use crate::context_db::message_index::Coverage;

const LIVE_RESERVED: usize = 2;
const LIVE_LIMIT: usize = 4;
const KEEPER_READERS_PER_SESSION: usize = 2;
// Five projects can each run a history search and still leave one reader for
// short keeper calls. Limit the pool so it cannot grow with the project list.
const KEEPER_LIMIT: usize = 6;
/// After a read-only connection could not be opened, searches read on the
/// shared connection for this long before another one is tried.
const RETRY_AFTER: Duration = Duration::from_secs(60);
/// How often a search waiting for a reader asks whether it is still wanted.
/// Nothing wakes it when its caller leaves.
const STILL_WANTED_EVERY: Duration = Duration::from_millis(20);

/// Who asks for a reader, and how long it waits for one.
#[derive(Clone, Copy)]
pub(super) enum Wanted<'a> {
    /// A search that is answered however long it takes.
    Live,
    /// A search that waits until this says that nobody wants it any more.
    LiveUnless(&'a dyn Fn() -> bool),
    /// The memory keeper, within its own quota, until this deadline.
    Keeper(Instant),
}

impl Wanted<'_> {
    pub(super) fn is_over(self) -> bool {
        match self {
            Self::Live => false,
            Self::LiveUnless(stop) => stop(),
            Self::Keeper(deadline) => Instant::now() >= deadline,
        }
    }

    /// The longest to sleep before asking [`Self::is_over`] again.
    fn nap(self) -> Option<Duration> {
        match self {
            Self::Live => None,
            Self::LiveUnless(_) => Some(STILL_WANTED_EVERY),
            Self::Keeper(deadline) => Some(deadline.saturating_duration_since(Instant::now())),
        }
    }
}

/// One read-only connection and the coverage proof it last made.
pub(super) struct Reader {
    conn: Connection,
    coverage: Coverage,
}

#[derive(Default)]
struct Pool {
    idle: Vec<Reader>,
    /// Connections open, idle or in use.
    open: usize,
    /// Connections leased to or being opened for the memory keeper.
    keeper_leases: usize,
    keeper_sessions: usize,
    retry_at: Option<Instant>,
}

impl Pool {
    fn keeper_limit(&self) -> usize {
        self.keeper_sessions
            .max(1)
            .saturating_mul(KEEPER_READERS_PER_SESSION)
            .min(KEEPER_LIMIT)
    }

    fn capacity(&self) -> usize {
        // A keeper that ended may still have a query leaving its snapshot.
        // Keep the live reservation while those excess leases drain.
        LIVE_RESERVED + self.keeper_limit().max(self.keeper_leases)
    }

    fn eligible(&self, keeper: bool) -> bool {
        if keeper {
            self.keeper_leases < self.keeper_limit()
        } else {
            self.live_leases() < LIVE_LIMIT
        }
    }

    fn live_leases(&self) -> usize {
        self.open - self.idle.len() - self.keeper_leases
    }

    fn trim(&mut self) -> Vec<Reader> {
        let count = self
            .open
            .saturating_sub(self.capacity())
            .min(self.idle.len());
        self.open -= count;
        self.idle.split_off(self.idle.len() - count)
    }
}

#[derive(Default)]
pub(super) struct Readers {
    pool: Mutex<Pool>,
    returned: Condvar,
}

/// A connection taken from the pool. Dropping it gives the connection
/// back, unless it still has a transaction open (a read that panicked):
/// that one is closed, so no later search can start inside an old
/// snapshot.
pub(super) struct Lease {
    readers: Arc<Readers>,
    reader: Option<Reader>,
    keeper: bool,
}

impl Lease {
    /// Open a reserved reader on the blocking thread if there was no idle
    /// connection. A failed speculative open doesn't put normal opens on hold.
    pub(super) fn open_spare(&mut self, path: &Path) -> Option<()> {
        if self.reader.is_none() {
            self.reader = Some(Reader {
                conn: open(path, super::CONTEXT_BUSY_TIMEOUT).ok()?,
                coverage: Coverage::default(),
            });
        }
        Some(())
    }

    pub(super) fn parts(&mut self) -> (&mut Connection, &mut Coverage) {
        let reader = self.reader.as_mut().expect("a lease holds its reader");
        (&mut reader.conn, &mut reader.coverage)
    }

    /// Close the connection instead of giving it back.
    pub(super) fn discard(mut self) {
        self.reader = None;
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut pool = self.readers.lock();
        pool.keeper_leases -= usize::from(self.keeper);
        match self.reader.take() {
            Some(reader) if reader.conn.is_autocommit() => pool.idle.push(reader),
            _ => pool.open -= 1,
        }
        let excess = pool.trim();
        drop(pool);
        // Waking only a keeper waiter could leave a live search asleep while
        // the memory keeper is still at its cap.
        self.readers.returned.notify_all();
        drop(excess);
    }
}

impl Readers {
    fn lock(&self) -> std::sync::MutexGuard<'_, Pool> {
        self.pool.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn keeper_session_started(&self) {
        self.lock().keeper_sessions += 1;
        self.returned.notify_all();
    }

    pub(super) fn keeper_session_stopped(&self) {
        let mut pool = self.lock();
        pool.keeper_sessions -= 1;
        let excess = pool.trim();
        drop(pool);
        drop(excess);
    }

    /// Reserve a spare live place immediately. Leave the keeper's entire
    /// quota and one further live place available to ordinary reads.
    pub(super) fn try_spare(self: &Arc<Self>) -> Option<Lease> {
        let mut pool = match self.pool.try_lock() {
            Ok(pool) => pool,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        // During open backoff a nominally free place might not have a
        // usable connection. Keep the existing readers for ordinary work.
        if pool.live_leases() + 1 >= LIVE_RESERVED.min(LIVE_LIMIT)
            || pool.retry_at.is_some_and(|at| Instant::now() < at)
        {
            return None;
        }
        let reader = pool.idle.pop();
        if reader.is_none() {
            if pool.open >= pool.capacity() {
                return None;
            }
            pool.open += 1;
        }
        Some(Lease {
            readers: Arc::clone(self),
            reader,
            keeper: false,
        })
    }

    /// An idle connection, a new one, or the next eligible one given back.
    /// `None` when no connection can be opened or the wait is over.
    pub(super) fn lease(self: &Arc<Self>, path: &Path, wanted: Wanted<'_>) -> Option<Lease> {
        let keeper = matches!(wanted, Wanted::Keeper(_));
        let mut pool = self.lock();
        loop {
            if wanted.is_over() {
                return None;
            }
            let eligible = pool.eligible(keeper);
            if let Some(reader) = eligible.then(|| pool.idle.pop()).flatten() {
                pool.keeper_leases += usize::from(keeper);
                return Some(Lease {
                    readers: Arc::clone(self),
                    reader: Some(reader),
                    keeper,
                });
            }
            if eligible && pool.open < pool.capacity() {
                if pool.retry_at.is_some_and(|at| Instant::now() < at) {
                    return None;
                }
                pool.open += 1;
                pool.keeper_leases += usize::from(keeper);
                drop(pool);
                let opened = open(path, super::CONTEXT_BUSY_TIMEOUT);
                let mut pool = self.lock();
                return match opened {
                    Ok(conn) => {
                        pool.retry_at = None;
                        Some(Lease {
                            readers: Arc::clone(self),
                            reader: Some(Reader {
                                conn,
                                coverage: Coverage::default(),
                            }),
                            keeper,
                        })
                    }
                    Err(error) => {
                        pool.open -= 1;
                        pool.keeper_leases -= usize::from(keeper);
                        let excess = pool.trim();
                        if pool.retry_at.is_none() {
                            tracing::info!(
                                path = %path.display(),
                                %error,
                                "ck-mc: mc.db: searches read on the shared connection"
                            );
                        }
                        pool.retry_at = Some(Instant::now() + RETRY_AFTER);
                        drop(pool);
                        self.returned.notify_all();
                        drop(excess);
                        None
                    }
                };
            }
            pool = if let Some(nap) = wanted.nap() {
                self.returned
                    .wait_timeout(pool, nap)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            } else {
                self.returned
                    .wait(pool)
                    .unwrap_or_else(PoisonError::into_inner)
            };
        }
    }
}

/// A read-only connection to the store, refused unless the store is at the
/// schema version this build reads and in WAL mode, where readers and
/// writers never wait for each other.
pub(super) fn open(path: &Path, busy_timeout: std::time::Duration) -> Result<Connection, String> {
    let conn = crate::sqlite_checkpoint::open_context(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| error.to_string())?;
    conn.busy_timeout(busy_timeout)
        .map_err(|error| error.to_string())?;
    let found = super::live_schema_version(&conn).map_err(|error| error.to_string())?;
    if found != i64::from(super::SCHEMA_VERSION) {
        return Err(format!(
            "the store is at schema version {found}; this ck-mc reads version {}",
            super::SCHEMA_VERSION
        ));
    }
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .map_err(|error| error.to_string())?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(format!("the store is in {mode} mode, not WAL"));
    }
    crate::memory_profile::visibility::install_sql(&conn).map_err(|error| error.to_string())?;
    Ok(conn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context_db::ContextDb;

    #[test]
    fn spare_search_reader_leaves_a_live_place_and_the_keepers_quota() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
        let spare = db.try_spare_search_reader().unwrap();
        let full = || assert!(db.try_spare_search_reader().is_none());
        full();
        let keeper = |work: &dyn Fn()| {
            db.with_keeper_search_reader_until(
                Instant::now() + Duration::from_secs(60),
                |conn, _| {
                    assert!(conn.is_readonly("main").unwrap());
                    work();
                },
            )
            .expect("optional words must leave the keeper's readers free");
        };
        spare
            .read(|conn, _| {
                assert!(conn.is_readonly("main").unwrap());
                keeper(&|| {
                    keeper(&|| {
                        db.with_search_reader(|conn, _| {
                            assert!(conn.is_readonly("main").unwrap());
                            full();
                        })
                    })
                });
            })
            .unwrap();
        assert!(db.try_spare_search_reader().is_some());
    }

    #[test]
    fn spare_search_reader_keeps_the_idle_reader_for_live_search_in_open_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
        db.with_search_reader(|conn, _| assert!(conn.is_readonly("main").unwrap()));
        db.readers.lock().retry_at = Some(Instant::now() + RETRY_AFTER);
        assert!(db.try_spare_search_reader().is_none());
        db.with_search_reader(|conn, _| assert!(conn.is_readonly("main").unwrap()));
    }
}
