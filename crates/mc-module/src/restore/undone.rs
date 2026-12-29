//! The first start after a restore was taken back.
//!
//! CortexKit leaves a file in the data folder when it put the previous stores
//! back after this module had already run on the restored ones. A nightly task
//! can then have been worked, and paid for, on stores that are gone.

use std::fs;

use cortexkit_restore::folder::{Undone, UNDONE_NAME};
use rusqlite::{params, Connection, TransactionBehavior};

use crate::context_db::ContextDb;
use crate::dreamer::cron;

/// Moves the nightly tasks on and then deletes the file. Returns false only
/// if the tasks are still held back because the new schedule wasn't saved.
pub(crate) fn settle(db: &ContextDb, now: impl FnOnce() -> i64) -> bool {
    let folder = super::startup::folder_of(&db.path);
    let undone = Undone::take(folder);
    let (from, until) = match &undone {
        Ok(None) => return true,
        Ok(Some(undone)) => (time(undone.restored_at_ms), time(undone.undone_at_ms)),
        Err(error) => {
            failed(error);
            // Without the times, whatever is due may have been done.
            (i64::MIN, now())
        }
    };
    if let Err(error) = db.with_connection(|conn| {
        crate::sqlite_checkpoint::durable_commits(conn, |conn| skip_worked(conn, from, until))
    }) {
        failed(&error);
        return false;
    }
    let deleted = match undone {
        Ok(Some(undone)) => undone.done().map_err(|error| error.to_string()),
        _ => fs::remove_file(folder.join(UNDONE_NAME)).map_err(|error| error.to_string()),
    };
    if let Err(error) = deleted {
        failed(&error);
    }
    true
}

fn time(ms: u64) -> i64 {
    i64::try_from(ms).unwrap_or(i64::MAX)
}

fn failed(error: &dyn std::fmt::Display) {
    tracing::warn!(%error, "ck-mc: settling the nights since a restore that was taken back failed");
}

/// A task that was already overdue at the restore got its next regular time
/// there, so what counts is whether a regular time lies between the two, not
/// only the time that is saved here.
fn skip_worked(conn: &mut Connection, from: i64, until: i64) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let due = tx
        .prepare(
            "SELECT level, owner_id, task, schedule, next_due_at FROM dream_schedules
             WHERE schedule != '' AND next_due_at <= ?1",
        )?
        .query_map([until], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (level, owner, task, schedule, due) in due {
        if due < from && !cron::next_due(&schedule, from).is_some_and(|slot| slot <= until) {
            continue;
        }
        tx.execute(
            "UPDATE dream_schedules SET next_due_at = ?4
             WHERE level = ?1 AND owner_id = ?2 AND task = ?3",
            params![level, owner, task, cron::next_due(&schedule, until)],
        )?;
    }
    tx.commit()
}
