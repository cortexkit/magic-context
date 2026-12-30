//! Compatibility with newer stores, using the shared cortexkit-store mark.

use rusqlite::{params, Connection};

pub const CONTEXT: &str = "context";
pub const SESSIONS: &str = "sessions";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Compatibility {
    Current,
    Older,
    AheadUsable,
    TooNew,
}

impl Compatibility {
    /// Readers cannot migrate, so only these two states can serve them.
    pub fn can_serve(self) -> bool {
        matches!(self, Self::Current | Self::AheadUsable)
    }
}

pub fn compare(conn: &Connection, namespace: &str, found: i64, current: u32) -> Compatibility {
    compare_for_start(conn, namespace, found, current).unwrap_or(Compatibility::TooNew)
}

pub fn compare_for_start(
    conn: &Connection,
    namespace: &str,
    found: i64,
    current: u32,
) -> rusqlite::Result<Compatibility> {
    Ok(match found.cmp(&i64::from(current)) {
        std::cmp::Ordering::Equal => Compatibility::Current,
        std::cmp::Ordering::Less => Compatibility::Older,
        std::cmp::Ordering::Greater => {
            let needed = conn.query_row(
                "SELECT version FROM cortexkit_schema_needed WHERE namespace = ?1",
                [namespace],
                |row| row.get::<_, u32>(0),
            );
            match needed {
                Ok(needed) if needed <= current => Compatibility::AheadUsable,
                Err(error) if crate::startup_error::sqlite_damage_code(&error).is_some() => {
                    return Err(error);
                }
                // Without a readable mark the store is too new to serve.
                _ => Compatibility::TooNew,
            }
        }
    })
}

/// A versioned step. Harmless is opt-in: old statements must still work and
/// understand new rows, ignoring the change must be safe, and newer code must
/// handle rows the older program writes without rerunning the step.
#[derive(Clone, Copy)]
pub struct Step {
    pub version: u32,
    pub harmless: Option<&'static str>,
}

impl Step {
    pub const fn needed(version: u32) -> Self {
        Self {
            version,
            harmless: None,
        }
    }

    /// `reason` says why an older program can serve the store after this step.
    pub const fn harmless(version: u32, reason: &'static str) -> Self {
        Self {
            version,
            harmless: Some(reason),
        }
    }
}

pub fn log_ahead(store: &str, current: u32, found: i64) {
    tracing::info!(
        store,
        supported_version = current,
        found_version = found,
        "Store was migrated by a newer version; this version can go on with it."
    );
}

/// Write the mark inside the same transaction as the step and schema version.
pub fn record_needed(
    tx: &rusqlite::Transaction<'_>,
    namespace: &str,
    version: u32,
) -> rusqlite::Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS cortexkit_schema_needed (
            namespace TEXT PRIMARY KEY,
            version INTEGER NOT NULL
         );",
    )?;
    tx.execute(
        "INSERT INTO cortexkit_schema_needed (namespace, version) VALUES (?1, ?2)
         ON CONFLICT (namespace) DO UPDATE SET version = excluded.version",
        params![namespace, version],
    )?;
    Ok(())
}

/// Raise the mark when a harmless step's feature is used for the first time
/// and its rows need a program that knows them. Never lowers it: a later step
/// may already need more. Call it in the transaction that writes those rows.
pub fn raise_needed(
    tx: &rusqlite::Transaction<'_>,
    namespace: &str,
    version: u32,
) -> rusqlite::Result<()> {
    let marked = tx.query_row(
        "SELECT version FROM cortexkit_schema_needed WHERE namespace = ?1",
        [namespace],
        |row| row.get::<_, u32>(0),
    )?;
    record_needed(tx, namespace, version.max(marked))
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::io::{Seek, SeekFrom, Write};

    use super::*;

    #[test]
    fn damaged_mark_in_a_newer_store_is_not_a_version_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let mut conn = Connection::open(&path).unwrap();
        let tx = conn.transaction().unwrap();
        tx.pragma_update(None, "user_version", 126).unwrap();
        record_needed(&tx, SESSIONS, 125).unwrap();
        tx.commit().unwrap();
        assert_eq!(
            compare_for_start(&conn, SESSIONS, 126, 125).unwrap(),
            Compatibility::AheadUsable
        );
        let page: u32 = conn
            .query_row(
                "SELECT rootpage FROM sqlite_schema WHERE name = 'cortexkit_schema_needed'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let size: u32 = conn
            .pragma_query_value(None, "page_size", |row| row.get(0))
            .unwrap();
        assert!(page > 1, "the schema itself must stay readable");
        drop(conn);
        let mut file = OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::Start(u64::from(page - 1) * u64::from(size)))
            .unwrap();
        file.write_all(&[0; 8]).unwrap();
        drop(file);

        let conn = mc_base::sqlite_checkpoint::immutable(&path).unwrap();
        let found: i64 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(found, 126);
        let error = compare_for_start(&conn, SESSIONS, found, 125).unwrap_err();
        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseCorrupt)
        );
    }
}
