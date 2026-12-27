//! The key families in `mc.db`'s shared metadata table. Unknown
//! families are diagnostic information only: a retire never deletes by
//! inference from an unrecognized key.

use std::collections::BTreeMap;

use rusqlite::{params, Connection};

use crate::metadata_keys::{class, names, Class::*};
use crate::move_batches;

pub(crate) fn move_families() -> [&'static str; 5] {
    names(MoveRecord)
        .collect::<Vec<_>>()
        .try_into()
        .expect("five move record families")
}

pub(crate) fn session_keys(session: &str) -> impl Iterator<Item = String> + '_ {
    names(Session).map(move |prefix| format!("{prefix}{session}"))
}

pub(crate) fn outgoing_hold_range(session: &str) -> (String, String) {
    debug_assert_eq!(
        names(OutgoingHold).next(),
        Some(crate::agent_data::outgoing::PREFIX)
    );
    crate::agent_data::outgoing::session_bounds(session)
}

pub(crate) fn compartment_keys(id: i64) -> impl Iterator<Item = String> {
    names(Compartment).map(move |prefix| format!("{prefix}{id}"))
}

pub(crate) fn tag_owner_range(session: &str) -> (String, String) {
    let prefix = names(TagOwner).next().expect("tag owner family");
    // Same encoding as the plugin's tagTombstoneOwnerRange: only the
    // session is JSON-quoted; the harness suffix need not be known.
    let stem = format!("{prefix}{}", serde_json::json!(session));
    (format!("{stem}:"), format!("{stem};"))
}

pub(crate) fn index_skip_range(session: &str) -> (String, String) {
    debug_assert_eq!(
        names(IndexSkip).next(),
        Some(move_batches::SEARCH_SKIP_PREFIX)
    );
    move_batches::search_skip_bounds(session)
}

/// Only the offline diagnostic enumerates the key column. A retire deletes
/// by exact key or the indexed range for one owner, never by scanning it.
pub(crate) fn unknown(conn: &Connection) -> rusqlite::Result<BTreeMap<String, u64>> {
    let mut statement = conn.prepare("SELECT key FROM schema_migrations_meta")?;
    let mut rows = statement.query([])?;
    let mut counts = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let key: String = row.get(0)?;
        if class(&key).is_none() {
            // A bare key may itself be private; name only family prefixes.
            let prefix = key
                .split_once(':')
                .map_or("no_prefix", |(prefix, _)| prefix);
            *counts.entry(prefix.to_owned()).or_default() += 1;
        }
    }
    Ok(counts)
}

pub(crate) fn erase_exact(
    tx: &Connection,
    keys: impl IntoIterator<Item = String>,
) -> rusqlite::Result<u64> {
    let mut statement = tx.prepare_cached("DELETE FROM schema_migrations_meta WHERE key = ?1")?;
    let mut removed = 0;
    for key in keys {
        removed += statement.execute([key])? as u64;
    }
    Ok(removed)
}

pub(crate) fn has_session_key(conn: &Connection, session: &str) -> rusqlite::Result<bool> {
    let mut exists =
        conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM schema_migrations_meta WHERE key = ?1)")?;
    for key in session_keys(session) {
        if exists.query_row([key], |row| row.get::<_, bool>(0))? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Delete metadata in one chat's indexed range, in bounded transactions.
/// The caller has already enabled secure deletion on the connection.
pub(crate) fn erase_range(
    conn: &mut Connection,
    bounds: (String, String),
    phase: &str,
    removed: &mut super::delete::Removed,
) -> Result<(), String> {
    let (low, high) = bounds;
    let any: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_migrations_meta WHERE key >= ?1 AND key < ?2)",
            params![low, high],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if !any {
        return Ok(());
    }
    let mut writer = move_batches::Writer::new(conn)?;
    let mut first = true;
    loop {
        let limit = writer.limit(phase).min(256);
        let gone = writer.grouped(phase, |tx| {
            // Bound the erase by its last key. SQLite can plan a table
            // scan for DELETE ... IN (SELECT ... LIMIT ...), even when
            // the subquery itself uses the index.
            tx.prepare_cached("DELETE FROM schema_migrations_meta INDEXED BY sqlite_autoindex_schema_migrations_meta_1
                WHERE key >= ?1 AND key < ?2 AND key <= COALESCE((
                    SELECT key FROM schema_migrations_meta INDEXED BY sqlite_autoindex_schema_migrations_meta_1
                    WHERE key >= ?1 AND key < ?2 ORDER BY key LIMIT 1 OFFSET (?3 - 1)
                ), ?2)")
                .and_then(|mut statement| statement.execute(params![low, high, limit as i64]))
                .map_err(|error| error.to_string())
        })?;
        removed.held(phase, writer.last_held(), gone as u64, first);
        removed.rows += gone as u64;
        first = false;
        if gone < limit {
            break;
        }
    }
    writer.finish()
}

#[cfg(test)]
#[path = "metadata_tests.rs"]
mod tests;

#[cfg(test)]
pub(crate) use crate::metadata_keys::test_guard;
