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
fn checkpoint(conn: &Connection, mode: &str) -> Result<bool, String> {
    match conn.query_row(&format!("PRAGMA main.wal_checkpoint({mode})"), [], |row| {
        row.get::<_, i64>(0)
    }) {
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
