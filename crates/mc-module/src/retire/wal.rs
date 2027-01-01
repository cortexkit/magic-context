//! After a delete: reset each store's write-ahead log, so the copies of the
//! deleted chat's pages it still holds go. Secure delete zeroes the pages
//! the delete writes, but older versions of those pages stay in the
//! `-wal` file beside the store until the log is reset. A reset needs no
//! reader to be using the log, so it is tried without waiting: a few times,
//! some seconds apart, and given up when a reader or writer stays; the
//! copies then go when ordinary work next resets the log.

use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, ErrorCode};

/// How many times a store's log reset is tried after a delete.
pub(crate) const ATTEMPTS: usize = 3;

/// How long apart the tries are.
pub(crate) const APART: Duration = Duration::from_secs(10);

/// What one try to reset a store's log found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Reset {
    /// The log is empty again.
    Done,
    /// The store keeps no write-ahead log: nothing to reset.
    NoLog,
    /// A reader or writer was using the log: tried again later.
    Busy,
}

/// Empty the log of the context store at `path` after text was erased from
/// its tables, away from the connection serving chats. The first try is made
/// here. While a reader or writer uses the log, a thread makes the other
/// tries, so the caller never waits. The erasure itself is already committed:
/// no try can undo it or make it fail.
pub(crate) fn reset_erased_context(path: &Path) {
    if emptied(path) {
        return;
    }
    let path = path.to_owned();
    let _ = std::thread::Builder::new()
        .name("mc-log-reset".into())
        .spawn(move || {
            crate::thread_protection::protect_or_abort("log reset");
            try_again(&path, || std::thread::sleep(APART))
        });
}

/// Empty the log when texts were erased since this was last asked. A delete for
/// good that came from another computer has no command here that would do it.
pub(crate) fn reset_after_erasures(db: &crate::context_db::ContextDb, seen: &mut i64) {
    let count = db.with_connection(|conn| mc_db::shared_store::erasure_generation(conn));
    if let Some(count) = count.ok().filter(|count| count != seen) {
        *seen = count;
        reset_erased_context(&db.path);
    }
}

/// The tries after the first one, with `wait` before each.
pub(super) fn try_again(path: &Path, mut wait: impl FnMut()) -> bool {
    (1..ATTEMPTS).any(|_| {
        wait();
        emptied(path)
    })
}

/// One try on a connection of its own: whether the log holds nothing now.
fn emptied(path: &Path) -> bool {
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE;
    let Ok(conn) = crate::sqlite_checkpoint::open_context(path, flags) else {
        return false;
    };
    conn.busy_timeout(Duration::ZERO).is_ok()
        && matches!(try_reset(&conn), Ok(Reset::Done | Reset::NoLog))
}

/// Try once, without waiting, to copy the log into the store and empty it.
/// The connection waits for no lock meanwhile (its busy timeout is zero),
/// and it gets its own timeout back afterwards, also when the try fails. The
/// copy that needs no lock runs first, so the reset itself, which keeps
/// writers out while it runs, has little left to copy.
pub(crate) fn try_reset(conn: &Connection) -> Result<Reset, String> {
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .map_err(|error| error.to_string())?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Ok(Reset::NoLog);
    }
    let waited: i64 = conn
        .pragma_query_value(None, "busy_timeout", |row| row.get(0))
        .map_err(|error| error.to_string())?;
    conn.busy_timeout(Duration::ZERO)
        .map_err(|error| error.to_string())?;
    let reset = checkpoint(conn, "PASSIVE").and_then(|_| checkpoint(conn, "TRUNCATE"));
    let restored = conn
        .busy_timeout(Duration::from_millis(u64::try_from(waited).unwrap_or(0)))
        .map_err(|error| error.to_string());
    let reset = reset?;
    restored?;
    Ok(if reset { Reset::Done } else { Reset::Busy })
}

/// One checkpoint in `mode`: whether it ran to its end. A lock held by
/// another connection is a busy answer, not an error.
fn checkpoint(conn: &Connection, mode: &'static str) -> Result<bool, String> {
    #[cfg(test)]
    let busy_timeout = checkpoint_test::busy_timeout_if_recording(conn);
    #[cfg(test)]
    let mut counts = None;
    let reply = conn.query_row(&format!("PRAGMA main.wal_checkpoint({mode})"), [], |row| {
        let busy = row.get::<_, i64>(0)?;
        #[cfg(test)]
        if busy_timeout.is_some() {
            counts = Some((busy, row.get(1)?, row.get(2)?));
        }
        Ok(busy)
    });
    #[cfg(test)]
    if let Some(busy_timeout) = busy_timeout {
        checkpoint_test::record(mode, busy_timeout, counts);
    }
    match reply {
        Ok(busy) => Ok(busy == 0),
        Err(rusqlite::Error::SqliteFailure(error, _))
            if matches!(
                error.code,
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(test)]
pub(super) mod checkpoint_test {
    use std::cell::RefCell;

    use rusqlite::Connection;

    #[derive(Debug, PartialEq, Eq)]
    pub(crate) struct Checkpoint {
        pub mode: &'static str,
        pub busy_timeout: i64,
        // SQLite reports busy, frames in the log, and frames checkpointed.
        // A checkpoint that returns a SQLite error has no reply row.
        pub counts: Option<(i64, i64, i64)>,
    }

    thread_local! {
        static CHECKPOINT_TRACE: RefCell<Option<Vec<Checkpoint>>> = const { RefCell::new(None) };
    }

    /// Record the statements on this thread without affecting other tests.
    pub(crate) fn start() {
        CHECKPOINT_TRACE.with(|trace| assert!(trace.replace(Some(Vec::new())).is_none()));
    }

    pub(crate) fn take() -> Vec<Checkpoint> {
        CHECKPOINT_TRACE.with(|trace| trace.take().unwrap())
    }

    pub(super) fn busy_timeout_if_recording(conn: &Connection) -> Option<i64> {
        CHECKPOINT_TRACE.with(|trace| {
            trace.borrow().as_ref().map(|_| {
                conn.pragma_query_value(None, "busy_timeout", |row| row.get(0))
                    .unwrap()
            })
        })
    }

    pub(super) fn record(mode: &'static str, busy_timeout: i64, counts: Option<(i64, i64, i64)>) {
        CHECKPOINT_TRACE.with(|trace| {
            trace.borrow_mut().as_mut().unwrap().push(Checkpoint {
                mode,
                busy_timeout,
                counts,
            });
        });
    }
}
