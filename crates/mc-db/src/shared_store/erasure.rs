use mc_share::{Change, Content, Entropy, Version};
use rusqlite::{params, Connection, OptionalExtension};

use super::{change_over, records};

const GENERATION: &str = "shared_erasure_generation";

/// How often texts were erased for good. When this number has changed, a full
/// set of memories that was prepared for the hub before must be built again
/// from the store, and the store's log must be emptied.
pub fn erasure_generation(conn: &Connection) -> rusqlite::Result<i64> {
    Ok(conn
        .prepare_cached("SELECT CAST(value AS INTEGER) FROM context_store_meta WHERE key = ?1")?
        .query_row([GENERATION], |r| r.get(0))
        .optional()?
        .unwrap_or(0))
}

pub fn invalidate_publication(conn: &Connection) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "INSERT INTO context_store_meta(key, value) VALUES (?1, '1')
         ON CONFLICT(key) DO UPDATE SET value = CAST(value AS INTEGER) + 1",
    )?
    .execute([GENERATION])?;
    Ok(())
}

pub fn overwriting<T>(
    conn: &Connection,
    erase: impl FnOnce() -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    let before: i64 = conn.pragma_query_value(None, "secure_delete", |row| row.get(0))?;
    if before == 1 {
        return erase();
    }
    conn.pragma_update(None, "secure_delete", 1)?;
    let result = erase();
    let restored = conn.pragma_update(None, "secure_delete", before);
    let value = result?;
    restored?;
    Ok(value)
}

/// Replace the stored body in the same transaction that erases its table row.
/// The caller enables secure deletion before removing the table row itself.
pub fn erase(tx: &Connection, id: &str) -> rusqlite::Result<()> {
    use change_over::Stage;

    if !change_over::started(tx)? {
        return Ok(());
    }
    let replace_now = match change_over::stage(tx)? {
        Stage::Legacy => false,
        Stage::Done(_) => true,
        // An unconverted row still needs its delete note: the converter will
        // make its tombstone when it reaches that id.
        Stage::Converting => tx
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM shared_rows WHERE id = ?1
                    AND (shared_rank IS NOT NULL OR private_rank IS NOT NULL))",
            )?
            .query_row([id], |r| r.get(0))?,
    };
    if replace_now {
        replace(tx, Version::deleted(id.to_owned()))?;
    }
    Ok(())
}

pub fn erase_reviewed(
    tx: &Connection,
    id: &str,
    removal: &str,
    computers: &[String],
) -> rusqlite::Result<()> {
    let row = records::get_row(tx, id)?;
    let prior = row.winner().ok_or(rusqlite::Error::InvalidQuery)?;
    let entropy = tx
        .prepare_cached("SELECT random(), random(), random()")?
        .query_row([], |r| {
            Ok(Entropy {
                actor: r.get::<_, i64>(0)? as u64,
                last: r.get::<_, i64>(1)? as u64,
                tie: r.get::<_, i64>(2)? as u64,
            })
        })?;
    let rank = prior
        .rank()
        .advance(Change::Removal, crate::memory_writes::now_ms(), entropy)
        .ok_or(rusqlite::Error::InvalidQuery)?;
    let content = Content::Removed {
        computers: computers.to_vec(),
        extra: [("removal_id".into(), removal.into())]
            .into_iter()
            .collect(),
    };
    let version =
        Version::new(id.to_owned(), rank, content).ok_or(rusqlite::Error::InvalidQuery)?;
    replace(tx, version)
}

fn replace(tx: &Connection, version: Version) -> rusqlite::Result<()> {
    let id = version.id().to_owned();
    let deleted = version.content().is_deleted();
    let before = records::get_row(tx, &id)?;
    let mut row = before.clone();
    // A row that already had a shared version needs an exportable tombstone
    // even if its body is no longer eligible. Never export a private-only id.
    row.local(version, records::was_shared(tx, &id)?);
    let (_, counter) = records::state_and_change(tx)?;
    let change = records::write_row(tx, &id, &before, &mut row, counter)?;
    if change != counter {
        records::save_change(tx, change)?;
    }
    tx.prepare_cached(
        "UPDATE shared_rows SET oversize_rank = NULL, undisplayed_rank = NULL WHERE id = ?1",
    )?
    .execute([&id])?;
    crate::shared_changes::take_notes(tx, &id)?;
    if deleted {
        tx.prepare_cached(
            "UPDATE replica_ids SET local_id = NULL, deleted_at = ?2 WHERE global_id = ?1",
        )?
        .execute(params![id, crate::memory_writes::now_ms()])?;
    }
    tx.prepare_cached("DELETE FROM replica_outbox WHERE global_id = ?1 AND change <> 'delete'")?
        .execute([&id])?;
    tx.prepare_cached("DELETE FROM replica_passed WHERE global_id = ?1")?
        .execute([&id])?;
    // Also without a stored body: what was prepared earlier may still hold one.
    invalidate_publication(tx)?;
    Ok(())
}
