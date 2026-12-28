use std::{
    borrow::Cow,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use rusqlite::{params, types::Value, Connection, OptionalExtension, TransactionBehavior};

use crate::{context_db::ContextDb, context_migrations::cjk_117::CURSOR};

pub(super) const SCAN_ROWS: usize = 200;
pub const WRITE_HOLD: Duration = Duration::from_millis(25);
const LOG_ROWS: usize = 100_000;

pub fn spawn(path: PathBuf) {
    tokio::spawn(async move {
        tokio::time::sleep(super::BOOT_QUIET).await;
        loop {
            let path = path.clone();
            let result = tokio::task::spawn_blocking(move || run(&path)).await;
            match result
                .map_err(|error| error.to_string())
                .and_then(|result| result)
            {
                Ok(()) => break,
                Err(error) => {
                    tracing::warn!(target: "mc_module::upkeep::cjk_reindex", %error, "ck-mc: CJK history reindex will retry")
                }
            }
            tokio::time::sleep(super::INTERVAL).await;
        }
    });
}

pub fn run(path: &Path) -> Result<(), String> {
    let db = ContextDb::open_background(path)?;
    if db
        .with_connection(|conn| cursor(conn))
        .map_err(|error| error.to_string())?
        .is_none()
    {
        return Ok(());
    }
    tracing::info!(target: "mc_module::upkeep::cjk_reindex", "ck-mc: CJK history reindex started");
    let started = Instant::now();
    let (mut rows_read, mut rows_rewritten) = (0, 0);
    let mut next_log = LOG_ROWS;
    loop {
        let batch_started = Instant::now();
        let progress = db
            .with_connection(|conn| batch(conn, WRITE_HOLD))
            .map_err(|error| error.to_string())?;
        rows_read += progress.scanned;
        rows_rewritten += progress.rewritten;
        if rows_read >= next_log {
            tracing::info!(target: "mc_module::upkeep::cjk_reindex",
                rows_read,
                rows_rewritten,
                "ck-mc: CJK history reindex progress"
            );
            next_log += LOG_ROWS;
        }
        if progress.done {
            tracing::info!(target: "mc_module::upkeep::cjk_reindex", rows_read, rows_rewritten, elapsed_ms = %started.elapsed().as_millis(), "ck-mc: CJK history reindex finished");
            return Ok(());
        }
        // A writer backing off in SQLite can miss a 1 ms gap after a rewrite.
        // Leave a full hold window before reacquiring the lock after a write
        // or a slow scan, but keep the short pause for cheap, unchanged rows.
        let pause = if progress.rewritten > 0 || batch_started.elapsed() >= WRITE_HOLD {
            WRITE_HOLD
        } else {
            Duration::from_millis(1)
        };
        std::thread::sleep(pause);
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Progress {
    done: bool,
    scanned: usize,
    rewritten: usize,
    #[cfg(test)]
    bytes: usize,
}

impl Progress {
    fn finished() -> Self {
        Self {
            done: true,
            ..Self::default()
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

fn batch(conn: &mut Connection, hold_limit: Duration) -> rusqlite::Result<Progress> {
    if cursor(conn)?.is_none() {
        return Ok(Progress::finished());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let held = Instant::now();
    let progress = rewrite(&tx, || held.elapsed() >= hold_limit)?;
    tx.commit()?;
    Ok(progress)
}

fn rewrite(tx: &Connection, past_deadline: impl Fn() -> bool) -> rusqlite::Result<Progress> {
    let Some(mut last) = cursor(tx)? else {
        return Ok(Progress::finished());
    };
    let mut rewritten = 0;
    let mut bytes = 0usize;
    let mut scanned = 0;
    let mut done = false;
    let mut read = tx.prepare_cached(
        "SELECT rowid, session_id, message_ordinal, message_id, role, content
           FROM message_history_fts WHERE rowid > ?1 ORDER BY rowid LIMIT 1",
    )?;
    let mut delete = tx.prepare_cached("DELETE FROM message_history_fts WHERE rowid = ?1")?;
    let mut insert = tx.prepare_cached(
        "INSERT INTO message_history_fts(rowid, session_id, message_ordinal, message_id, role, content)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    while scanned < SCAN_ROWS && (scanned == 0 || !past_deadline()) {
        // Reset the read before changing the FTS table. Interleaving reads and
        // writes lets the time cap bound both kinds of work, not just scanning.
        let next = read
            .query_row([last], |row| {
                let update = match row
                    .get::<_, Option<String>>(5)?
                    .as_deref()
                    .map(crate::cjk::cjk_split)
                {
                    Some(Cow::Owned(split)) => Some((
                        row.get::<_, Value>(1)?,
                        row.get::<_, Value>(2)?,
                        row.get::<_, Value>(3)?,
                        row.get::<_, Value>(4)?,
                        split,
                    )),
                    _ => None,
                };
                Ok((row.get::<_, i64>(0)?, update))
            })
            .optional()?;
        let Some((id, update)) = next else {
            done = true;
            break;
        };
        if let Some((session, ordinal, message, role, split)) = update {
            let next_bytes = bytes.saturating_add(split.len());
            // An oversized row can go alone, so the cursor cannot get stuck.
            if rewritten > 0 && next_bytes > crate::search::messages::INDEX_TEXT_BYTES {
                break;
            }
            delete.execute([id])?;
            insert.execute(params![id, session, ordinal, message, role, split])?;
            bytes = next_bytes;
            rewritten += 1;
        }
        last = id;
        scanned += 1;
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
        scanned,
        rewritten,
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
            let uncommitted = rewrite(&tx, || false).unwrap();
            assert_eq!(uncommitted.rewritten, 1, "two rows fit raw but not split");
            assert_eq!(uncommitted.bytes, 191_997);
            assert_eq!(cursor(&tx).unwrap(), Some(3));
            assert_ne!(stored(&tx, 2), text);
            drop(tx);
            assert_eq!(stored(conn, 2), text);
            assert_eq!(cursor(conn).unwrap(), Some(0));
            assert_eq!(batch(conn, Duration::MAX).unwrap(), uncommitted);
        });
        drop(db);

        let reopened = ContextDb::open_background(&path).unwrap();
        reopened.with_connection(|conn| {
            assert_eq!(cursor(conn).unwrap(), Some(3));
            assert_eq!(batch(conn, Duration::MAX).unwrap(), Progress {done: false, scanned: 1, rewritten: 1, bytes: 191_997});
            assert_eq!(cursor(conn).unwrap(), Some(4));
            assert_eq!(batch(conn, Duration::MAX).unwrap(), Progress {done: true, scanned: 1, rewritten: 1, bytes: 263_997});
            assert_eq!(cursor(conn).unwrap(), None);
            assert_eq!(stored(conn, 1), "quiet café");
            assert_eq!(stored(conn, 3), "plain text");
            assert_eq!(crate::cjk::original(&stored(conn, 4)), text);
            assert_eq!(crate::cjk::original(&stored(conn, 5)), oversized);
            assert_eq!(conn.query_row("SELECT typeof(message_ordinal) || ':' || message_ordinal FROM message_history_fts WHERE rowid=5", [], |r| r.get::<_, String>(0)).unwrap(), "text:01");
            assert_eq!(batch(conn, Duration::MAX).unwrap(), Progress::finished());
        });
    }

    #[test]
    fn cjk_walk_releases_the_writer_at_the_deadline_even_below_the_byte_cap() {
        let mut db = ContextDb::fresh_in_memory();
        for id in 1..=3 {
            db.execute(
                "INSERT INTO message_history_fts(rowid, content) VALUES (?1, 'a中文b')",
                [id],
            )
            .unwrap();
        }
        let first = batch(&mut db, Duration::ZERO).unwrap();
        assert_eq!((first.scanned, first.rewritten, first.done), (1, 1, false));
        assert_eq!(cursor(&db).unwrap(), Some(1));
        let remainder = batch(&mut db, Duration::MAX).unwrap();
        assert_eq!(
            (remainder.scanned, remainder.rewritten, remainder.done),
            (2, 2, true)
        );
        assert_eq!(cursor(&db).unwrap(), None);
    }

    #[test]
    fn cjk_walk_logs_start_progress_and_completion_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let db = ContextDb::create(&path).unwrap();
        db.with_connection(|conn| {
            conn.execute_batch(
                "WITH RECURSIVE seq(id) AS (SELECT 1 UNION ALL SELECT id+1 FROM seq WHERE id<100001)
                 INSERT INTO message_history_fts(rowid, content)
                 SELECT id, CASE id WHEN 100001 THEN 'a中文b' ELSE 'English' END FROM seq;",
            )
            .unwrap();
        });
        let (first, logs) = crate::test_log::logged(|| run(&path));
        first.unwrap();
        let lines: Vec<_> = logs
            .lines()
            .filter(|line| line.contains("CJK history reindex"))
            .collect();
        assert_eq!(lines.len(), 3, "{logs}");
        assert!(lines[0].contains("reindex started"), "{logs}");
        assert!(
            lines[1].contains("reindex progress")
                && (lines[1].contains("rows_read=100000") || lines[1].contains("rows_read=100001")),
            "{logs}"
        );
        assert!(
            lines[2].contains("reindex finished")
                && lines[2].contains("rows_read=100001")
                && lines[2].contains("rows_rewritten=1")
                && lines[2].contains("elapsed_ms="),
            "{logs}"
        );

        let (second, logs) = crate::test_log::logged(|| run(&path));
        second.unwrap();
        assert!(!logs.contains("CJK history reindex"), "{logs}");
    }
}
