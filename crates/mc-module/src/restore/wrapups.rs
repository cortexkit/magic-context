use rusqlite::{Connection, TransactionBehavior};

use crate::app_read::summarizer::{Ending, Wrapup};

pub(crate) const REASON: &str = "backup_restored";

pub(crate) fn stop(conn: &mut Connection, now: i64) -> rusqlite::Result<usize> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Older writers could save a target without its progress. Record the
    // stop without guessing how much of such a wrap-up was done.
    let mut fallback = Wrapup::new(now, 1, 0);
    fallback.end(Ending::BackupRestored, now);
    let fallback = serde_json::to_string(&fallback).expect("a wrap-up status serializes");
    // End the wrap-up rather than pause its timer: otherwise a chat opened
    // later can still pick up the old target. The target's absence also makes
    // a second startup before acknowledgement leave the recorded reason alone.
    let changed = tx.execute(
        "UPDATE sessions SET state = json_remove(json_set(state, '$.summarizer_status', json_set(
            CASE WHEN json_type(state, '$.summarizer_status') = 'object'
                 THEN json_extract(state, '$.summarizer_status') ELSE '{}' END,
            '$.wrapup', json_set(
               CASE WHEN json_type(state, '$.summarizer_status.wrapup') = 'object'
                    THEN json_extract(state, '$.summarizer_status.wrapup') ELSE ?1 END,
               '$.end', json_extract(?1, '$.end')))),
            '$.wrapup_target', '$.wrapup_retry')
         WHERE CASE WHEN json_valid(state) THEN
           json_type(state, '$.wrapup_target') = 'object'
           AND json_extract(state, '$.wrapup_retry.stopped') = 0
         ELSE 0 END",
        [fallback],
    )?;
    tx.commit()?;
    Ok(changed)
}
