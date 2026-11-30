use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior};

use crate::context_db::{ContextDb, CONTEXT_BUSY_TIMEOUT};
use crate::memory_profile::STRETCH_PROMPT_EPOCH;

enum StartupMark {
    FirstWritesOnly,
    Current,
    Marked(usize),
}

impl ContextDb {
    /// Before serving sessions, mark every stored stretch text as due for a
    /// rewrite, once for each value of `STRETCH_PROMPT_EPOCH` (the number that
    /// is raised when the stretch prompt changes enough to rewrite old texts).
    /// The old forms stay readable until the background writer replaces them.
    pub fn mark_stretch_rewrites(&self, now: i64) -> rusqlite::Result<usize> {
        let result = self.with_connection(|conn| {
            if let Some(&allowed) = self.stretch_rewrite_admission.get() {
                return Ok(if allowed {
                    StartupMark::Current
                } else {
                    StartupMark::FirstWritesOnly
                });
            }
            // Startup can wait longer for a database lock than an active session can.
            let result = conn.busy_timeout(Duration::from_secs(2)).and_then(|()| {
                let marked = mark(conn, now);
                let restored = conn.busy_timeout(CONTEXT_BUSY_TIMEOUT);
                marked.and_then(|state| restored.map(|()| state))
            });
            let allowed = matches!(result, Ok(StartupMark::Current | StartupMark::Marked(_)));
            let _ = self.stretch_rewrite_admission.set(allowed);
            result
        });
        match result? {
            StartupMark::Marked(count) => {
                tracing::info!(count, "ck-mc: marked history stretches for prompt rewrite");
                Ok(count)
            }
            StartupMark::Current | StartupMark::FirstWritesOnly => Ok(0),
        }
    }
}

fn mark(conn: &mut Connection, now: i64) -> rusqlite::Result<StartupMark> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let stored = tx
        .query_row(
            "SELECT value FROM context_store_meta WHERE key = 'stretch_prompt_epoch'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    let stored = stored.as_deref().unwrap_or("1");
    let Ok(epoch) = stored.parse::<u64>() else {
        let preview: String = stored.chars().take(64).collect();
        tracing::warn!(
            key = "stretch_prompt_epoch",
            value = ?preview,
            "ck-mc: invalid history stretch prompt epoch; rewriting is off"
        );
        return Ok(StartupMark::FirstWritesOnly);
    };
    if epoch > STRETCH_PROMPT_EPOCH {
        return Ok(StartupMark::FirstWritesOnly);
    }
    if epoch == STRETCH_PROMPT_EPOCH {
        return Ok(StartupMark::Current);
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
    Ok(StartupMark::Marked(count))
}

#[cfg(test)]
#[path = "epoch_tests.rs"]
mod tests;
