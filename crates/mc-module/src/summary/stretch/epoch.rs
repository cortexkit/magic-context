use rusqlite::{types::Type, OptionalExtension, TransactionBehavior};

use crate::context_db::ContextDb;
use crate::memory_profile::STRETCH_PROMPT_EPOCH;

impl ContextDb {
    /// Mark existing stretch texts once per prompt epoch before serving sessions.
    /// Keep the old forms readable until the background writer replaces them.
    pub fn mark_stretch_rewrites(&self, now: i64) -> rusqlite::Result<usize> {
        let marked = self.with_connection(|conn| -> rusqlite::Result<_> {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let stored = tx
                .query_row(
                    "SELECT value FROM context_store_meta WHERE key = 'stretch_prompt_epoch'",
                    [],
                    |row| {
                        row.get::<_, String>(0)?.parse::<u64>().map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                0,
                                Type::Text,
                                Box::new(error),
                            )
                        })
                    },
                )
                .optional()?
                .unwrap_or(1);
            if stored >= STRETCH_PROMPT_EPOCH {
                return Ok(None);
            }
            // Match HistoryStretch::has_text: a title alone is not printable.
            let count = tx.execute(
                "UPDATE history_stretches SET next_attempt_at = ?1, attempts = 0
                 WHERE p4 IS NOT NULL AND (p1 IS NOT NULL OR p2 IS NOT NULL OR p3 IS NOT NULL)",
                [now],
            )?;
            tx.execute(
                "INSERT INTO context_store_meta(key, value) VALUES ('stretch_prompt_epoch', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [STRETCH_PROMPT_EPOCH.to_string()],
            )?;
            tx.commit()?;
            Ok(Some(count))
        })?;
        if let Some(count) = marked {
            tracing::info!(count, "ck-mc: marked history stretches for prompt rewrite");
        }
        Ok(marked.unwrap_or(0))
    }
}

#[cfg(test)]
#[path = "epoch_tests.rs"]
mod tests;
