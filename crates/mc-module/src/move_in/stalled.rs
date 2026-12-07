//! Find unfinished local moves for Doctor and the serving module's upkeep.

use std::collections::{hash_map::Entry, HashMap};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, OpenFlags};

use super::{fence_key, FENCE_PREFIX};

const OVERDUE_MS: u64 = 10 * 60 * 1_000;
const WARN_AGAIN: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Overdue {
    pub(crate) source_harness: String,
    pub(crate) source_session: String,
    pub(crate) destination_harness: String,
    pub(crate) destination_session: String,
    started_ms: u64,
}

pub(crate) fn overdue(conn: &Connection, unix_ms: i64) -> rusqlite::Result<Vec<Overdue>> {
    let Ok(now) = u64::try_from(unix_ms) else {
        return Ok(Vec::new());
    };
    let end = format!("{};", FENCE_PREFIX.trim_end_matches(':'));
    // Read only the fence records, through the key index. A move leaves one
    // record under each of its two chats; only the one under the source chat
    // is reported, so a move is listed once. Its age is counted from the
    // `moved_at` time in its `prepared` part.
    let mut statement = conn.prepare(
        "SELECT key,value FROM schema_migrations_meta INDEXED BY sqlite_autoindex_schema_migrations_meta_1
         WHERE key >= ?1 AND key < ?2 ORDER BY key",
    )?;
    let mut rows = statement.query(params![FENCE_PREFIX, end])?;
    let mut found = Vec::new();
    while let Some(row) = rows.next()? {
        let key: String = row.get(0)?;
        let raw: String = row.get(1)?;
        let Ok(record) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let Some(started_ms) = record["prepared"]["moved_at"].as_u64() else {
            continue;
        };
        if record["state"] != "moving" || now.saturating_sub(started_ms) <= OVERDUE_MS {
            continue;
        }
        let (Some(from), Some(source), Some(to), Some(target)) = (
            record["source_harness"].as_str(),
            record["source_session"].as_str(),
            record["harness"].as_str(),
            record["session"].as_str(),
        ) else {
            continue;
        };
        if key == fence_key(from, source) {
            found.push(Overdue {
                source_harness: from.to_owned(),
                source_session: source.to_owned(),
                destination_harness: to.to_owned(),
                destination_session: target.to_owned(),
                started_ms,
            });
        }
    }
    Ok(found)
}

/// A serving loop remembers a warning for one hour, even if a clock change
/// makes the same move temporarily look too young to warn about.
#[derive(Default)]
pub(crate) struct Warnings(HashMap<Overdue, Instant>);

impl Warnings {
    pub(crate) async fn check(
        &mut self,
        path: PathBuf,
        unix_ms: i64,
        clock: impl FnOnce() -> Instant,
    ) {
        let read = tokio::task::spawn_blocking(move || {
            let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            overdue(&conn, unix_ms)
        })
        .await;
        if let Ok(Ok(moves)) = read {
            self.warn(moves, clock());
        }
    }

    fn warn(&mut self, moves: Vec<Overdue>, now: Instant) {
        self.0
            .retain(|_, last| now.duration_since(*last) < WARN_AGAIN);
        for movement in moves {
            if let Entry::Vacant(warning) = self.0.entry(movement) {
                let movement = warning.key();
                tracing::warn!(
                    source_harness = %movement.source_harness,
                    source_session = %movement.source_session,
                    destination_harness = %movement.destination_harness,
                    destination_session = %movement.destination_session,
                    "ck-mc: a local chat move has been unfinished for more than 10 minutes; if it has stopped, send the same move request again."
                );
                warning.insert(now);
            }
        }
    }
}

#[cfg(test)]
#[path = "stalled_tests.rs"]
mod tests;
