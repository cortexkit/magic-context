use std::collections::HashMap;

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use crate::context_db::ContextDb;

const REASON: &str = "Interrupted when this computer restored a backup.";

pub(super) fn take_over(
    db: &ContextDb,
    key: &str,
    now: i64,
    previous_reminders: impl FnOnce() -> Option<u64>,
) -> rusqlite::Result<(bool, u64)> {
    db.with_connection(|conn| {
        crate::sqlite_checkpoint::durable_commits(conn, |conn| {
            take_over_in(conn, key, now, previous_reminders)
        })
    })
}

fn take_over_in(
    conn: &mut Connection,
    key: &str,
    now: i64,
    previous_reminders: impl FnOnce() -> Option<u64>,
) -> rusqlite::Result<(bool, u64)> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let receipt: Option<String> = tx
        .query_row(
            "SELECT value FROM context_store_meta WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()?;
    // The backup cannot tell whether the old plugin has since been replaced.
    // Once restored, its imported knowledge is in use, not safe to roll back.
    tx.execute(
        "UPDATE app_moves SET state='switched',problem=NULL,updated_at_ms=?1
         WHERE state IN ('running','ready','failed')",
        [now],
    )?;
    if let Some(floor) = receipt
        .as_deref()
        .and_then(|value| value.parse::<u64>().ok())
    {
        // Re-running with a later clock could skip a regular slot that this
        // restore already chose, so the receipt and changes share a commit.
        tx.commit()?;
        return Ok((false, floor));
    }
    // Older versions left the receipt as "done" and saved only the takeover time.
    let first_start = if receipt.is_some() {
        mc_db::restored_notices::taken_over_at(&tx)?
    } else {
        now
    };
    let first_start = u64::try_from(first_start).unwrap_or_default();
    let floor =
        previous_reminders().map_or(first_start, |high| first_start.max(high.saturating_add(1)));
    tx.execute(
        "INSERT INTO context_store_meta (key, value) VALUES (?1, ?2)
           ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, floor.to_string()],
    )?;
    if receipt.is_some() {
        tx.commit()?;
        return Ok((false, floor));
    }

    reschedule(&tx, now)?;
    super::notices::hold(&tx, now)?;
    super::keeper::close(&tx)?;
    // Close active work and also disarm interrupted runs with a saved retry.
    // A restart must not mistake either for work this computer can resume.
    tx.execute(
        "UPDATE dream_task_runs SET batches_json = json_remove(
             json_set(batches_json, '$[0].scheduled_run.disposition', 'not_resumable'),
             '$[0].scheduled_run.resume_at')
         WHERE (ended_at IS NULL OR outcome = 'interrupted') AND
             CASE WHEN json_valid(batches_json)
                  THEN json_type(batches_json, '$[0].scheduled_run') = 'object'
                   AND (ended_at IS NULL
                     OR json_extract(batches_json, '$[0].scheduled_run.resume_at') IS NOT NULL
                     OR json_extract(batches_json, '$[0].scheduled_run.disposition') IS NULL)
                  ELSE 0 END",
        [],
    )?;
    tx.execute(
        "UPDATE dream_task_runs SET ended_at = ?1, outcome = 'interrupted', error = ?2
           WHERE ended_at IS NULL",
        params![now, REASON],
    )?;
    // These locks track processes. No process that took them is still using
    // the restored store.
    tx.execute("DELETE FROM dream_locks", [])?;
    tx.commit()?;
    Ok((true, floor))
}

fn reschedule(tx: &Connection, now: i64) -> rusqlite::Result<()> {
    let mut read = tx.prepare(
        "SELECT s.level, s.owner_id, s.task, s.schedule, s.last_status = 'waiting' OR EXISTS (
           SELECT 1 FROM dream_task_runs r
             WHERE r.level = s.level AND r.owner_id = s.owner_id AND r.task = s.task
               AND (r.ended_at IS NULL OR (r.outcome = 'interrupted' AND
                 CASE WHEN json_valid(r.batches_json) THEN
                   json_extract(r.batches_json, '$[0].scheduled_run.resume_at') = s.next_due_at
                   AND json_extract(r.batches_json, '$[0].scheduled_run.schedule') = s.schedule
                 ELSE 0 END))) AS interrupted
         FROM dream_schedules s WHERE s.next_due_at <= ?1 OR interrupted IS TRUE",
    )?;
    let rows = read
        .query_map([now], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<bool>>(4)?.unwrap_or(false),
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut slots = HashMap::new();
    let mut write = tx.prepare(
        "UPDATE dream_schedules SET next_due_at = ?4,
              last_status = CASE WHEN ?5 THEN 'interrupted' ELSE last_status END,
              last_error = CASE WHEN ?5 THEN ?6 ELSE last_error END
          WHERE level = ?1 AND owner_id = ?2 AND task = ?3",
    )?;
    for (level, owner, task, cron, interrupted) in rows {
        let next = *slots
            .entry(cron.clone())
            .or_insert_with(|| crate::dreamer::cron::next_due(&cron, now));
        write.execute(params![level, owner, task, next, interrupted, REASON])?;
    }
    Ok(())
}
