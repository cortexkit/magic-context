//! Fill in the summaries that predate the word index, and create the index of
//! their word keys. Live writes use triggers.

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use crate::{
    context_db::ContextDb,
    context_migrations::{summary_search_123 as schema, summary_words_128},
};

use super::cjk_reindex::{SCAN_ROWS, WRITE_HOLD};

const READ_ROWS: i64 = 500;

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
                    tracing::warn!(target: "mc_module::upkeep::summary_fts", %error, "ck-mc: summary word backfill will retry")
                }
            }
            tokio::time::sleep(super::INTERVAL).await;
        }
    });
}

fn run(path: &Path) -> Result<(), String> {
    let db = ContextDb::open_background(path)?;
    while !db
        .with_connection(batch)
        .map_err(|error| error.to_string())?
    {
        // Give other writers a full hold interval to take the lock.
        std::thread::sleep(WRITE_HOLD);
    }
    db.with_connection(|conn| key_index(conn))
        .map_err(|error| error.to_string())
}

/// Create the index of word keys where the schema step that added them left it
/// out: in a store with many summaries ([`summary_words_128::KEY_INDEX`]).
/// Creating it keeps all writers out while it reads every summary, so read them
/// here once without a lock: what comes from memory afterwards takes a fraction
/// of the time.
fn key_index(conn: &Connection) -> rusqlite::Result<()> {
    if conn
        .prepare(
            "SELECT 1 FROM sqlite_schema WHERE type='index' AND name='compartments_fts_words_keys'",
        )?
        .exists([])?
    {
        return Ok(());
    }
    let mut read = conn.prepare(
        "SELECT max(id), count(words_key) FROM
            (SELECT id, words_key FROM compartments WHERE id > ?1 ORDER BY id LIMIT ?2)",
    )?;
    let mut last = 0;
    while let Some(id) =
        read.query_row(params![last, READ_ROWS], |row| row.get::<_, Option<i64>>(0))?
    {
        last = id;
        std::thread::sleep(Duration::from_millis(1));
    }
    conn.execute_batch(summary_words_128::KEY_INDEX)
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
            summary_words_128::insert_values("c"),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_background_creates_the_key_index_that_the_step_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let db = ContextDb::create_for_tests(&path).unwrap();
        db.with_connection(|conn| {
            conn.execute_batch(&format!(
                "DROP INDEX compartments_fts_words_keys;
                 WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<{})
                 INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,words_key,created_at)
                 SELECT 'chat','mock',i,i,i,'title','copper',CASE WHEN i=3 THEN 'earlier' END,0 FROM n;",
                READ_ROWS + 1
            ))
            .unwrap();
        });
        for _ in 0..2 {
            run(&path).unwrap();
        }
        db.with_connection(|conn| {
            let sql = "SELECT words_key FROM compartments
                        WHERE session_id='chat' AND harness='mock' AND words_key IS NOT NULL";
            // EXPLAIN alone doesn't notice that another connection changed the
            // schema; a query that runs does.
            let key: String = conn.query_row(sql, [], |row| row.get(0)).unwrap();
            assert_eq!(key, "earlier");
            let plan: String = conn
                .query_row(&format!("EXPLAIN QUERY PLAN {sql}"), [], |row| row.get(3))
                .unwrap();
            assert!(plan.contains("compartments_fts_words_keys"), "{plan}");
        });
    }
}
