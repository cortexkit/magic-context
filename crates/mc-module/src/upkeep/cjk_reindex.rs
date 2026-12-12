use std::{borrow::Cow, path::Path, time::Duration};

use rusqlite::{params, types::Value, Connection, OptionalExtension, TransactionBehavior};

use crate::{context_db::ContextDb, context_migrations::cjk_117::CURSOR};

const SCAN_ROWS: usize = 200;

pub(crate) fn run(path: &Path) -> Result<(), String> {
    let db = ContextDb::open_background(path)?;
    loop {
        let progress = db
            .with_connection(batch)
            .map_err(|error| error.to_string())?;
        if progress.done {
            return Ok(());
        }
        // Let foreground writers acquire the lock between maintenance batches.
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Progress {
    done: bool,
    #[cfg(test)]
    rewritten: usize,
    #[cfg(test)]
    bytes: usize,
}

impl Progress {
    fn finished() -> Self {
        Self {
            done: true,
            #[cfg(test)]
            rewritten: 0,
            #[cfg(test)]
            bytes: 0,
        }
    }
}

fn cursor(conn: &Connection) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT CAST(value AS INTEGER) FROM schema_migrations_meta WHERE key = ?1",
        [CURSOR],
        |row| row.get(0),
    )
    .optional()
}

fn batch(conn: &mut Connection) -> rusqlite::Result<Progress> {
    if cursor(conn)?.is_none() {
        return Ok(Progress::finished());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let progress = rewrite(&tx)?;
    tx.commit()?;
    Ok(progress)
}

fn rewrite(tx: &Connection) -> rusqlite::Result<Progress> {
    let Some(mut last) = cursor(tx)? else {
        return Ok(Progress::finished());
    };
    let mut pending = Vec::new();
    let mut bytes = 0usize;
    let mut scanned = 0;
    let mut done = false;
    {
        let mut read = tx.prepare_cached(
            "SELECT rowid, session_id, message_ordinal, message_id, role, content
               FROM message_history_fts WHERE rowid > ?1 ORDER BY rowid LIMIT ?2",
        )?;
        let mut rows = read.query(params![last, SCAN_ROWS as i64])?;
        while scanned < SCAN_ROWS {
            let Some(row) = rows.next()? else {
                done = true;
                break;
            };
            let id: i64 = row.get(0)?;
            if let Some(text) = row.get::<_, Option<String>>(5)? {
                if let Cow::Owned(split) = crate::cjk::cjk_split(&text) {
                    let next = bytes.saturating_add(split.len());
                    // Like the normal writer, allow an oversized message to
                    // make progress, but never combine it with another write.
                    if !pending.is_empty() && next > crate::search::messages::INDEX_TEXT_BYTES {
                        break;
                    }
                    bytes = next;
                    pending.push((
                        id,
                        row.get::<_, Value>(1)?,
                        row.get::<_, Value>(2)?,
                        row.get::<_, Value>(3)?,
                        row.get::<_, Value>(4)?,
                        split,
                    ));
                }
            }
            last = id;
            scanned += 1;
        }
    }
    let mut delete = tx.prepare_cached("DELETE FROM message_history_fts WHERE rowid = ?1")?;
    let mut insert = tx.prepare_cached(
        "INSERT INTO message_history_fts(rowid, session_id, message_ordinal, message_id, role, content)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    for (id, session, ordinal, message, role, split) in &pending {
        delete.execute([id])?;
        insert.execute(params![id, session, ordinal, message, role, split])?;
    }
    // Both changes commit together. Reopening after an interrupted transaction
    // starts from the last durable cursor, not the last row read.
    if done {
        tx.execute(
            "DELETE FROM schema_migrations_meta WHERE key = ?1",
            [CURSOR],
        )?;
    } else {
        tx.execute(
            "UPDATE schema_migrations_meta SET value = ?2 WHERE key = ?1",
            params![CURSOR, last.to_string()],
        )?;
    }
    Ok(Progress {
        done,
        #[cfg(test)]
        rewritten: pending.len(),
        #[cfg(test)]
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cjk_walk_caps_split_bytes_and_resumes_after_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let db = ContextDb::create(&path).unwrap();
        let text = "中".repeat(32_000);
        let oversized = "語".repeat(44_000);
        let stored = |conn: &Connection, id: i64| -> String {
            conn.query_row(
                "SELECT content FROM message_history_fts WHERE rowid=?1",
                [id],
                |r| r.get(0),
            )
            .unwrap()
        };
        db.with_connection(|conn| {
            for (id, body) in [(1, "quiet café"), (2, &text), (3, "plain text"), (4, &text), (5, &oversized)] {
                conn.execute("INSERT INTO message_history_fts(rowid, session_id, message_ordinal, message_id, role, content)
                              VALUES (?1, 's', '01', 'm', 'user', ?2)", params![id, body]).unwrap();
            }
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
            let uncommitted = rewrite(&tx).unwrap();
            assert_eq!(uncommitted.rewritten, 1, "two rows fit raw but not split");
            assert_eq!(uncommitted.bytes, 191_997);
            assert_eq!(cursor(&tx).unwrap(), Some(3));
            assert_ne!(stored(&tx, 2), text);
            drop(tx);
            assert_eq!(stored(conn, 2), text);
            assert_eq!(cursor(conn).unwrap(), Some(0));
            assert_eq!(batch(conn).unwrap(), uncommitted);
        });
        drop(db);

        let reopened = ContextDb::open_background(&path).unwrap();
        reopened.with_connection(|conn| {
            assert_eq!(cursor(conn).unwrap(), Some(3));
            assert_eq!(batch(conn).unwrap(), Progress {done: false, rewritten: 1, bytes: 191_997});
            assert_eq!(cursor(conn).unwrap(), Some(4));
            assert_eq!(batch(conn).unwrap(), Progress {done: true, rewritten: 1, bytes: 263_997});
            assert_eq!(cursor(conn).unwrap(), None);
            assert_eq!(stored(conn, 1), "quiet café");
            assert_eq!(stored(conn, 3), "plain text");
            assert_eq!(crate::cjk::original(&stored(conn, 4)), text);
            assert_eq!(crate::cjk::original(&stored(conn, 5)), oversized);
            assert_eq!(conn.query_row("SELECT typeof(message_ordinal) || ':' || message_ordinal FROM message_history_fts WHERE rowid=5", [], |r| r.get::<_, String>(0)).unwrap(), "text:01");
            assert_eq!(batch(conn).unwrap(), Progress::finished());
        });
    }
}
