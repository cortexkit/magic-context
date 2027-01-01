//! Fill in the summaries that predate the word index. Live writes use triggers.

use std::{path::PathBuf, time::Instant};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior};

use crate::{context_db::ContextDb, context_migrations::summary_search_123 as schema};

use super::cjk_reindex::{SCAN_ROWS, WRITE_HOLD};

pub fn spawn(path: PathBuf) {
    tokio::spawn(async move {
        tokio::time::sleep(super::BOOT_QUIET).await;
        loop {
            let path = path.clone();
            let result = tokio::task::spawn_blocking(move || {
                let db = ContextDb::open_background(&path)?;
                while !db
                    .with_connection(batch)
                    .map_err(|error| error.to_string())?
                {
                    // Give other writers a full hold interval to take the lock.
                    std::thread::sleep(WRITE_HOLD);
                }
                Ok::<_, String>(())
            })
            .await;
            match result
                .map_err(|error| error.to_string())
                .and_then(|result| result)
            {
                Ok(()) => break,
                Err(error) => {
                    tracing::warn!(target: "mc_module::upkeep::summary_fts", %error, "ck-mc: summary word backfill will retry")
                }
            }
            tokio::time::sleep(super::INTERVAL).await;
        }
    });
}

pub fn batch(conn: &mut Connection) -> rusqlite::Result<bool> {
    let cursor = |conn: &Connection| {
        conn.query_row(
            "SELECT CAST(value AS INTEGER) FROM schema_migrations_meta WHERE key = ?1",
            [schema::CURSOR],
            |row| row.get::<_, i64>(0),
        )
        .optional()
    };
    if cursor(conn)?.is_none() {
        return Ok(true);
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(mut last) = cursor(&tx)? else {
        return Ok(true);
    };
    let start = Instant::now();
    let mut done = false;
    {
        let mut next =
            tx.prepare_cached("SELECT id FROM compartments WHERE id > ?1 ORDER BY id LIMIT 1")?;
        let mut insert = tx.prepare_cached(&format!(
            "INSERT INTO compartments_fts(rowid, title, body, chat)
             SELECT {} FROM compartments AS c WHERE c.id = ?1
               AND NOT EXISTS (SELECT 1 FROM compartments_fts_docsize WHERE id = c.id)",
            crate::context_migrations::summary_words_128::insert_values("c"),
        ))?;
        for index in 0..SCAN_ROWS {
            if index > 0 && start.elapsed() >= WRITE_HOLD {
                break;
            }
            let Some(id) = next.query_row([last], |row| row.get(0)).optional()? else {
                done = true;
                break;
            };
            insert.execute([id])?;
            last = id;
        }
    }
    // Commit the new postings and the cursor together so a restart never
    // skips a summary whose postings did not reach disk.
    if done {
        tx.execute(
            "DELETE FROM schema_migrations_meta WHERE key = ?1",
            [schema::CURSOR],
        )?;
    } else {
        tx.execute(
            "UPDATE schema_migrations_meta SET value = ?2 WHERE key = ?1",
            rusqlite::params![schema::CURSOR, last.to_string()],
        )?;
    }
    tx.commit()?;
    Ok(done)
}
