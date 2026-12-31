//! Keep received versions even when this release's tables cannot show them.

use mc_share::{store::Unavailable, Rank, Version};
use rusqlite::{params, Connection, OptionalExtension, Transaction};

use super::{get_row, records, shared_changes, SqliteStore, WinnerHook};

pub(super) struct Undisplayed {
    id: String,
    rank: Rank,
    reason: &'static str,
}

impl Undisplayed {
    pub(super) fn committed(self) {
        // SQL errors may contain column values. Only report the static reason.
        tracing::warn!(global_id = self.id, rank = ?self.rank, reason = self.reason,
            "ck-mc: shared memories: retained a version this release cannot display");
    }
}

fn held_rank(conn: &Connection, id: &str) -> rusqlite::Result<Option<[u8; 64]>> {
    Ok(conn
        .prepare_cached("SELECT undisplayed_rank FROM shared_rows WHERE id = ?1")?
        .query_row([id], |r| r.get(0))
        .optional()?
        .flatten())
}

pub(crate) fn is_undisplayed(conn: &Connection, version: &Version) -> rusqlite::Result<bool> {
    Ok(held_rank(conn, version.id())? == Some(version.rank().to_sortable()))
}

pub(crate) fn clear_undisplayed(conn: &Connection, id: &str) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "UPDATE shared_rows SET undisplayed_rank = NULL, undisplayed_build = NULL
                        WHERE id = ?1 AND undisplayed_rank IS NOT NULL",
    )?
    .execute([id])?;
    Ok(())
}

pub(super) fn project(
    tx: &Transaction<'_>,
    hook: &dyn WinnerHook,
    build: Option<&str>,
    old: Option<&Version>,
    new: &Version,
) -> rusqlite::Result<Option<Undisplayed>> {
    let previous_hold = held_rank(tx, new.id())?;
    let reason = match hook.undisplayable_reason(new) {
        Some(reason) => Some(reason),
        None => {
            // Write the version outside this savepoint. Failure to display
            // it must not discard the shared record or stop the reader.
            let old = if previous_hold.is_some() { None } else { old };
            match attempt(tx, hook, old, new) {
                Err(error) if records::unreadable(&error) => {
                    // The row it replaces is damaged. This version is whole,
                    // so it takes that row's place.
                    tx.execute_batch("SAVEPOINT shared_row_clear")?;
                    hook.clear_unreadable(tx, new)?;
                    let refused = match attempt(tx, hook, None, new) {
                        Err(error) if records::unreadable(&error) => Some("damaged local row"),
                        result => result?,
                    };
                    if refused.is_some() {
                        tx.execute_batch("ROLLBACK TO shared_row_clear")?;
                    }
                    tx.execute_batch("RELEASE shared_row_clear")?;
                    refused
                }
                result => result?,
            }
        }
    };
    let Some(reason) = reason else {
        if previous_hold.is_some() {
            clear_undisplayed(tx, new.id())?;
        }
        return Ok(None);
    };
    let rank = new.rank().to_sortable();
    tx.prepare_cached(
        "UPDATE shared_rows SET undisplayed_rank = ?2, undisplayed_build = ?3 WHERE id = ?1",
    )?
    .execute(params![new.id(), rank, build])?;
    Ok((previous_hold != Some(rank)).then(|| Undisplayed {
        id: new.id().to_owned(),
        rank: new.rank(),
        reason,
    }))
}

/// Project inside a savepoint. Returns why the tables refuse this version.
fn attempt(
    tx: &Transaction<'_>,
    hook: &dyn WinnerHook,
    old: Option<&Version>,
    new: &Version,
) -> rusqlite::Result<Option<&'static str>> {
    tx.execute_batch("SAVEPOINT shared_row_projection")?;
    match hook.changed(tx, old, Some(new)) {
        Ok(()) => {
            tx.execute_batch("RELEASE shared_row_projection")?;
            Ok(None)
        }
        Err(error) => {
            tx.execute_batch("ROLLBACK TO shared_row_projection; RELEASE shared_row_projection")?;
            hook.row_constraint(&error).map(Some).ok_or(error)
        }
    }
}

pub(super) const HELD_WINNER: &str =
    "undisplayed_rank IS NOT NULL AND undisplayed_rank = COALESCE(private_rank, shared_rank)";
const FROM_HELD: &str = "shared_rows INDEXED BY shared_rows_undisplayed";

pub(super) fn held_winners() -> String {
    format!("{FROM_HELD} WHERE {HELD_WINNER}")
}

pub(super) fn retry(store: &SqliteStore, limit: usize) -> Result<usize, Unavailable> {
    let (Some(hook), Some(build)) = (store.hook.as_deref(), store.display_build.as_deref()) else {
        return Ok(0);
    };
    let to_retry = format!("{} AND undisplayed_build IS NOT ?1", held_winners());
    if limit == 0
        || !store.read(|conn| {
            conn.prepare_cached(&format!("SELECT EXISTS(SELECT 1 FROM {to_retry})"))?
                .query_row([build], |r| r.get(0))
        })?
    {
        return Ok(0);
    }
    loop {
        let (rows, notices, settled, more_notes) = store.write(|tx| {
            let budget = store.batch_budget();
            let settled = store.settle_tx(tx, shared_changes::BATCH_ROWS, &budget)?;
            if settled.rows != 0 {
                return Ok((0, Vec::new(), settled, shared_changes::has_notes(tx)?));
            }
            let sql = format!("SELECT id FROM {to_retry} ORDER BY id LIMIT ?2");
            let ids = tx
                .prepare_cached(&sql)?
                .query_map(
                    params![build, limit.min(shared_changes::BATCH_ROWS) as i64],
                    |r| r.get::<_, String>(0),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut rows = 0;
            let mut notices = Vec::new();
            if !ids.is_empty() {
                hook.begin(tx)?;
                for id in ids {
                    let row = get_row(tx, &id)?;
                    if let Some(winner) = row.winner() {
                        notices.extend(project(tx, hook, Some(build), None, winner)?);
                    } else {
                        // It is damaged. Mark it as tried by this build.
                        tx.prepare_cached(
                            "UPDATE shared_rows SET undisplayed_build = ?2 WHERE id = ?1",
                        )?
                        .execute(params![id, build])?;
                    }
                    rows += 1;
                    if budget.full(rows) {
                        break;
                    }
                }
                hook.finish(tx)?;
            }
            Ok((rows, notices, settled, false))
        })?;
        let settled = settled.committed(&store.db);
        for notice in notices {
            notice.committed();
        }
        if settled == 0 && rows != 0 {
            hook.committed(&store.db);
        }
        store.after_commit()?;
        if more_notes {
            return Err(Unavailable);
        }
        if settled == 0 {
            return Ok(rows);
        }
    }
}
