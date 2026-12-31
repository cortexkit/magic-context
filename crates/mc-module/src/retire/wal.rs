//! After a delete: reset each store's write-ahead log, so the copies of the
//! deleted chat's pages it still holds go. Secure delete zeroes the pages
//! the delete writes, but older versions of those pages stay in the
//! `-wal` file beside the store until the log is reset. A reset needs no
//! reader to be using the log, so it is tried without waiting: a few times,
//! some seconds apart, and given up when a reader or writer stays; the
//! copies then go when ordinary work next resets the log.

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

/// Try once away from the connection serving chats. Secure deletion rewrites
/// the main file once SQLite checkpoints the affected pages; an open reader can
/// delay that. This is not a condition for completing the logical removal.
pub(crate) fn reset_erased_context(path: &std::path::Path) {
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE;
    if let Ok(conn) = crate::sqlite_checkpoint::open_context(path, flags) {
        if conn.busy_timeout(Duration::ZERO).is_ok() {
            let _ = try_reset(&conn);
        }
    }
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
