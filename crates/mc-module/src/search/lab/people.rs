use std::time::Instant;

use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

use super::{show, text, History};
use crate::storage_name::StorageId;

// MATCH makes FTS5 walk the user-role postings instead of scanning all history.
// Keep exact equality because the tokenizer can also match roles such as `users`.
const PERSON_ROWS_SQL: &str = "SELECT f.rowid, f.session_id, CAST(f.message_ordinal AS INTEGER),
               f.message_id, f.content, m.message_time_ms
        FROM message_history_fts AS f LEFT JOIN message_fts_rowid_map AS m
         ON m.session_id=f.session_id AND m.message_ordinal=CAST(f.message_ordinal AS INTEGER) AND m.fts_rowid=f.rowid
       WHERE f.role='user' AND CAST(f.message_ordinal AS INTEGER)>0
         AND f.session_id IN (SELECT value FROM json_each(?1))
         AND message_history_fts MATCH 'role : user'";

pub(crate) struct PersonSnapshot {
    pub(crate) index: Connection,
    pub(crate) stats: PersonSnapshotStats,
}

#[derive(Serialize)]
pub(crate) struct PersonSnapshotStats {
    rows: usize,
    bytes: usize,
    build_ms: u128,
}

impl PersonSnapshot {
    pub(crate) fn build(
        source: &Connection,
        history: &History,
        stopped: impl Fn() -> bool,
    ) -> Result<Self, String> {
        let start = Instant::now();
        let mut index = Connection::open_in_memory().map_err(show)?;
        // Match the persistent message index's tokenizer and use the ordinary
        // message search against this projection, so its lexical fusion stays shared.
        index.execute_batch("CREATE VIRTUAL TABLE message_history_fts USING fts5(
            session_id UNINDEXED, message_ordinal UNINDEXED, message_id UNINDEXED,
            role, content, tokenize='porter unicode61');
            CREATE TABLE message_fts_rowid_map (
                session_id TEXT NOT NULL, message_ordinal INTEGER NOT NULL,
                fts_rowid INTEGER NOT NULL, message_time_ms INTEGER,
                PRIMARY KEY(session_id, message_ordinal, fts_rowid));
            CREATE TABLE message_history_index (session_id TEXT PRIMARY KEY, last_indexed_ordinal INTEGER,
                dirty_floor_ordinal INTEGER);").map_err(show)?;
        let tx = index.transaction().map_err(show)?;
        // The projection keeps each row's stored id, so one storage name
        // finds a chat's messages here and in the store it was taken from.
        let sessions: Vec<_> = history
            .sessions
            .iter()
            .filter(|s| !s.ambiguous)
            .filter_map(|s| s.stored.as_ref())
            .collect();
        for session in sessions.iter().map(|name| name.chat()) {
            let progress: Option<(i64, i64)> = source
                .query_row(
                    "SELECT last_indexed_ordinal, dirty_floor_ordinal FROM message_history_index WHERE session_id = ?1",
                    [session],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(show)?;
            // The search over this projection leaves out the rows of a
            // switched chat from the dirty mark on, as it does in the store.
            let (watermark, dirty) = progress.unwrap_or_default();
            tx.execute(
                "INSERT INTO message_history_index VALUES (?1, ?2, ?3)",
                params![session, watermark, dirty],
            )
            .map_err(show)?;
        }
        let mut rows = 0;
        let mut bytes = 0;
        if !sessions.is_empty() {
            let mut statement = source.prepare(PERSON_ROWS_SQL).map_err(show)?;
            let selected = serde_json::to_string(
                &sessions
                    .iter()
                    .map(|name| name.session())
                    .collect::<Vec<_>>(),
            )
            .expect("session IDs serialize");
            let mut source_rows = statement.query([selected]).map_err(show)?;
            let mut insert = tx.prepare("INSERT INTO message_history_fts(rowid, session_id, message_ordinal, message_id, role, content)
                VALUES (?1, ?2, ?3, ?4, 'user', ?5)").map_err(show)?;
            let mut map = tx
                .prepare("INSERT INTO message_fts_rowid_map VALUES (?1, ?2, ?3, ?4)")
                .map_err(show)?;
            while let Some(row) = source_rows.next().map_err(show)? {
                if stopped() {
                    return Err("the dreamer lab has ended".into());
                }
                let session: String = row.get(1).map_err(show)?;
                let content: String = row.get(4).map_err(show)?;
                let content = clean(&content);
                if content.is_empty() {
                    continue;
                }
                let rowid: i64 = row.get(0).map_err(show)?;
                let number: i64 = row.get(2).map_err(show)?;
                let id: String = row.get(3).map_err(show)?;
                let time: Option<i64> = row.get(5).map_err(show)?;
                insert
                    .execute(params![
                        rowid,
                        session,
                        number,
                        id,
                        crate::cjk::cjk_split(&content).as_ref()
                    ])
                    .map_err(show)?;
                map.execute(params![session, number, rowid, time])
                    .map_err(show)?;
                rows += 1;
                bytes += content.len();
            }
        }
        tx.commit().map_err(show)?;
        Ok(Self {
            index,
            stats: PersonSnapshotStats {
                rows,
                bytes,
                build_ms: start.elapsed().as_millis(),
            },
        })
    }
}

fn clean(content: &str) -> String {
    text::remove_system_reminders(&crate::cjk::original(content))
        .lines()
        .filter(|line| !tool_output(line.trim()))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

fn tool_output(line: &str) -> bool {
    if serde_json::from_str::<serde_json::Value>(line).is_ok() {
        return true;
    }
    // A truncated tool line may have lost the opening object and its leading
    // members. Require a remaining JSON member rather than just a final brace.
    line.ends_with('}')
        && std::iter::once(line)
            .chain(
                line.match_indices([',', '…'])
                    .map(|(at, delimiter)| line[at + delimiter.len()..].trim_start()),
            )
            .any(|tail| {
                tail.starts_with('"')
                    && serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&format!(
                        "{{{tail}"
                    ))
                    .is_ok()
            })
}

#[cfg(test)]
#[path = "people_tests.rs"]
mod tests;

pub(super) fn message(
    conn: &Connection,
    stored: &StorageId,
    number: i64,
) -> Result<Option<(String, Option<i64>)>, String> {
    if number > crate::storage_name::rows_through_id(conn, stored).map_err(show)? {
        return Ok(None);
    }
    let mapped: Option<(String, String, Option<i64>)> = conn
        .query_row(
            "SELECT f.role, f.content, m.message_time_ms FROM message_fts_rowid_map AS m
           JOIN message_history_fts AS f ON f.rowid=m.fts_rowid
           WHERE m.session_id=?1 AND m.message_ordinal=?2
             AND f.session_id=?1 AND CAST(f.message_ordinal AS INTEGER)=?2",
            params![stored, number],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(show)?;
    if let Some((role, body, date)) = mapped {
        let body = clean(&body);
        return Ok((role == "user" && !body.is_empty()).then_some((body, date)));
    }
    // Older stores may have indexed a message before its rowid was mapped.
    let mut statement = conn
        .prepare_cached(
            "SELECT f.content FROM message_history_fts AS f
        WHERE f.session_id=?1 AND CAST(f.message_ordinal AS INTEGER)=?2 AND f.role='user' LIMIT 2",
        )
        .map_err(show)?;
    let mut rows = statement.query(params![stored, number]).map_err(show)?;
    let Some(row) = rows.next().map_err(show)? else {
        return Ok(None);
    };
    let content: String = row.get(0).map_err(show)?;
    let content = clean(&content);
    if content.is_empty() || rows.next().map_err(show)?.is_some() {
        return Ok(None);
    }
    Ok(Some((content, None)))
}
