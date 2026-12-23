use std::collections::hash_map::DefaultHasher;
use std::collections::BTreeMap;
use std::hash::Hash;
use std::time::Instant;

use rusqlite::types::{Value, ValueRef};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

use super::{show, text, History, Stop};
use crate::storage_name::StorageId;

// MATCH makes FTS5 walk the user-role postings instead of scanning all history.
// Keep exact equality because the tokenizer can also match roles such as `users`.
pub(super) const PERSON_ROWS_SQL: &str = "SELECT f.rowid, f.session_id, CAST(f.message_ordinal AS INTEGER),
               f.message_id, f.content, m.message_time_ms
        FROM message_history_fts AS f LEFT JOIN message_fts_rowid_map AS m
         ON m.session_id=f.session_id AND m.message_ordinal=CAST(f.message_ordinal AS INTEGER) AND m.fts_rowid=f.rowid
       WHERE f.role='user' AND CAST(f.message_ordinal AS INTEGER)>0
         AND f.session_id IN (SELECT value FROM json_each(?1))
         AND message_history_fts MATCH 'role : user'";

/// How far below the newest row an update looks for rows it doesn't know. A
/// deleted row's number is used again only at the end of the table.
const REUSED_ROWS: i64 = 2_000;

/// The person's messages of the project's chats, cleaned and indexed on their
/// own, so that their ranking counts only them.
///
/// It is made once and kept level with the store: [`PersonCopy::sync`] reads
/// every message it holds again, by its row number, and compares it. That
/// takes a fraction of making the copy, whose cost is finding the project's
/// messages in the store and indexing them.
pub(crate) struct PersonCopy {
    pub(super) index: Connection,
    pub(crate) stats: PersonCopyStats,
    known: BTreeMap<i64, Known>,
    /// The number of the store's newest row when the copy was last level.
    newest: i64,
    /// Messages read into the copy, so a test can see what a search reads.
    pub(super) read: usize,
}

struct Known {
    /// The hash of the row as the store has it.
    print: u64,
    /// The bytes the copy holds of it; 0 when cleaning left nothing.
    bytes: usize,
    timed: bool,
}

#[derive(Clone, Copy, Default, Serialize)]
pub(crate) struct PersonCopyStats {
    pub(super) rows: usize,
    bytes: usize,
    build_ms: u128,
}

fn print(row: &rusqlite::Row<'_>, first: usize) -> rusqlite::Result<u64> {
    let mut hash = DefaultHasher::new();
    for column in first..first + 4 {
        match row.get_ref(column)? {
            ValueRef::Text(text) => text.hash(&mut hash),
            ValueRef::Integer(number) => number.hash(&mut hash),
            _ => 0.hash(&mut hash),
        }
    }
    Ok(std::hash::Hasher::finish(&hash))
}

impl PersonCopy {
    pub(super) fn new() -> Result<Self, String> {
        let index = Connection::open_in_memory().map_err(show)?;
        // The table and its tokenizer are those of the store's message index, so
        // the ordinary message search runs on this copy too.
        index.execute_batch("CREATE VIRTUAL TABLE message_history_fts USING fts5(
            session_id UNINDEXED, message_ordinal UNINDEXED, message_id UNINDEXED,
            role, content, tokenize='porter unicode61');
            CREATE TABLE message_fts_rowid_map (
                session_id TEXT NOT NULL, message_ordinal INTEGER NOT NULL,
                fts_rowid INTEGER NOT NULL, message_time_ms INTEGER,
                PRIMARY KEY(session_id, message_ordinal, fts_rowid)) WITHOUT ROWID;
            CREATE TABLE message_history_index (session_id TEXT PRIMARY KEY, last_indexed_ordinal INTEGER,
                dirty_floor_ordinal INTEGER);").map_err(show)?;
        Ok(Self {
            index,
            stats: PersonCopyStats::default(),
            known: BTreeMap::new(),
            newest: i64::MIN,
            read: 0,
        })
    }

    /// Bring the copy level with what `source` reads now. After an error the
    /// copy is not usable and must be made anew.
    pub(super) fn sync(
        &mut self,
        source: &Connection,
        history: &History,
        stop: Stop<'_>,
    ) -> Result<(), String> {
        let start = Instant::now();
        let first = self.newest == i64::MIN;
        let Self {
            index,
            stats,
            known,
            newest,
            read,
        } = self;
        let tx = index.transaction().map_err(show)?;
        // The copy keeps each row's stored id, so one storage name finds a
        // chat's messages here and in the store it was taken from.
        let sessions: Vec<_> = history
            .sessions
            .iter()
            .filter(|s| !s.ambiguous)
            .filter_map(|s| s.stored.as_ref())
            .collect();
        tx.execute("DELETE FROM message_history_index", [])
            .map_err(show)?;
        for session in sessions.iter().map(|name| name.chat()) {
            let progress: Option<(i64, i64)> = source
                .prepare_cached(
                    "SELECT last_indexed_ordinal, dirty_floor_ordinal FROM message_history_index WHERE session_id = ?1",
                )
                .map_err(show)?
                .query_row([session], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()
                .map_err(show)?;
            // When a chat is continued under another harness, this mark says from
            // which message on its rows are out of date. A search leaves those
            // out, here as in the store.
            let (watermark, dirty) = progress.unwrap_or_default();
            tx.prepare_cached("INSERT INTO message_history_index VALUES (?1, ?2, ?3)")
                .map_err(show)?
                .execute(params![session, watermark, dirty])
                .map_err(show)?;
        }
        {
            // Reading the row by its number from the table FTS5 keeps its
            // text in costs a third of asking FTS5 for it.
            let mut stored = source
                .prepare_cached(
                    "SELECT c0, c1, c2, c4, c3 = 'user' FROM message_history_fts_content WHERE id = ?1",
                )
                .map_err(show)?;
            let mut time = source
                .prepare_cached(
                    "SELECT message_time_ms IS NOT NULL FROM message_fts_rowid_map
                      WHERE session_id = ?1 AND message_ordinal = CAST(?2 AS INTEGER) AND fts_rowid = ?3",
                )
                .map_err(show)?;
            let mut gone = Vec::new();
            for (&rowid, known) in known.iter() {
                stop.check()?;
                let same = stored
                    .query_row([rowid], |row| {
                        if !row.get::<_, bool>(4)? || print(row, 0)? != known.print {
                            return Ok(false);
                        }
                        // A message's time can be filled in later.
                        Ok(known.timed
                            || !time
                                .query_row(
                                    params![
                                        row.get::<_, Value>(0)?,
                                        row.get::<_, Value>(1)?,
                                        rowid
                                    ],
                                    |row| row.get::<_, bool>(0),
                                )
                                .optional()?
                                .unwrap_or(false))
                    })
                    .optional()
                    .map_err(show)?;
                if same != Some(true) {
                    gone.push(rowid);
                }
            }
            for rowid in gone {
                let known = known.remove(&rowid).expect("a known message");
                if known.bytes == 0 {
                    continue;
                }
                stats.rows -= 1;
                stats.bytes -= known.bytes;
                tx.prepare_cached(
                    "DELETE FROM message_fts_rowid_map WHERE fts_rowid = ?1 AND (session_id, message_ordinal) =
                        (SELECT session_id, message_ordinal FROM message_history_fts WHERE rowid = ?1)",
                )
                .map_err(show)?
                .execute([rowid])
                .map_err(show)?;
                tx.prepare_cached("DELETE FROM message_history_fts WHERE rowid = ?1")
                    .map_err(show)?
                    .execute([rowid])
                    .map_err(show)?;
                // Its number may be another message's by now, wherever it is.
                *newest = (*newest).min(rowid);
            }
        }
        if !sessions.is_empty() {
            let mut statement = source
                .prepare_cached(&format!("{PERSON_ROWS_SQL} AND f.rowid > ?2"))
                .map_err(show)?;
            let selected = serde_json::to_string(
                &sessions
                    .iter()
                    .map(|name| name.session())
                    .collect::<Vec<_>>(),
            )
            .expect("session IDs serialize");
            let after = newest.saturating_sub(REUSED_ROWS);
            let mut source_rows = statement.query(params![selected, after]).map_err(show)?;
            let mut insert = tx.prepare_cached("INSERT INTO message_history_fts(rowid, session_id, message_ordinal, message_id, role, content)
                VALUES (?1, ?2, ?3, ?4, 'user', ?5)").map_err(show)?;
            let mut map = tx
                .prepare_cached("INSERT INTO message_fts_rowid_map VALUES (?1, ?2, ?3, ?4)")
                .map_err(show)?;
            let mut stored = source
                .prepare_cached(
                    "SELECT c0, c1, c2, c4 FROM message_history_fts_content WHERE id = ?1",
                )
                .map_err(show)?;
            while let Some(row) = source_rows.next().map_err(show)? {
                stop.check()?;
                let rowid: i64 = row.get(0).map_err(show)?;
                if known.contains_key(&rowid) {
                    continue;
                }
                *read += 1;
                let session: String = row.get(1).map_err(show)?;
                let content: String = row.get(4).map_err(show)?;
                let content = clean(&content);
                let time: Option<i64> = row.get(5).map_err(show)?;
                known.insert(
                    rowid,
                    Known {
                        print: stored
                            .query_row([rowid], |row| print(row, 0))
                            .map_err(show)?,
                        bytes: content.len(),
                        timed: time.is_some(),
                    },
                );
                if content.is_empty() {
                    continue;
                }
                let number: i64 = row.get(2).map_err(show)?;
                let id: String = row.get(3).map_err(show)?;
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
                stats.rows += 1;
                stats.bytes += content.len();
            }
        }
        tx.commit().map_err(show)?;
        self.newest = source
            .prepare_cached("SELECT COALESCE(MAX(id), 0) FROM message_history_fts_content")
            .map_err(show)?
            .query_row([], |row| row.get(0))
            .map_err(show)?;
        if first {
            // Indexing thousands of rows leaves the index in pieces, and the
            // pages the pieces had stay in memory until they are given back.
            self.index
                .execute_batch(
                    "INSERT INTO message_history_fts(message_history_fts) VALUES ('optimize');
                     PRAGMA temp_store = MEMORY; VACUUM;",
                )
                .map_err(show)?;
            self.stats.build_ms = start.elapsed().as_millis();
        }
        Ok(())
    }

    /// The bytes the copy holds.
    pub(super) fn bytes(&self) -> usize {
        let pages = |name: &str| -> i64 {
            self.index
                .pragma_query_value(None, name, |row| row.get(0))
                .unwrap_or(0)
        };
        (pages("page_count") * pages("page_size")) as usize
            + self.known.len() * size_of::<(i64, Known)>()
    }
}

pub(super) fn clean(content: &str) -> String {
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
