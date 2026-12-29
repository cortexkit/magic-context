use rusqlite::{Connection, ToSql, TransactionBehavior};

use crate::app_read::summarizer::{Ending, Wrapup};

pub(crate) const REASON: &str = "backup_restored";

pub(crate) fn stop(
    conn: &mut Connection,
    now: i64,
    reminder_floor: u64,
) -> rusqlite::Result<usize> {
    crate::sqlite_checkpoint::durable_commits(conn, |conn| {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = stop_in(&tx, now, None)?;
        renumber_reminders(&tx, reminder_floor)?;
        tx.commit()?;
        Ok(changed)
    })
}

/// The ids of a chat's reminders end in a number that counts up. The number in
/// the backup is older than ids that a runner already knows, and it would take
/// a new reminder with such an id for the old one. The new floor is the
/// larger of the first startup's timestamp and the previous store's highest
/// counter plus one.
/// A chat without a reminder in the backup may have got its first one since.
/// A repeated start also raises the numbers of this computer's own chats that
/// were already carried over. That only leaves a gap in them.
fn renumber_reminders(conn: &Connection, floor: u64) -> rusqlite::Result<usize> {
    // Compare the unsigned JSON integers as digits to avoid SQLite rounding
    // counters above its signed integer range to floating point.
    conn.execute(
        "UPDATE sessions SET state = json_set(state, '$.reminder_counter', json(?1))
         WHERE ?1 != '0' AND CASE WHEN json_valid(state) THEN
             CASE WHEN json_type(state, '$.reminder_counter') = 'integer'
                       AND substr(state -> '$.reminder_counter', 1, 1) != '-'
                  THEN (length(state -> '$.reminder_counter'), state -> '$.reminder_counter')
                       < (length(?1), ?1)
                  ELSE 1 END
             ELSE 0 END",
        [floor.to_string()],
    )
}

pub(super) fn reminder_high_water(conn: &Connection) -> rusqlite::Result<Option<u64>> {
    let mut statement = conn.prepare(
        "SELECT state -> '$.reminder_counter' FROM sessions WHERE
         CASE WHEN json_valid(state) THEN json_type(state, '$.reminder_counter') = 'integer' END",
    )?;
    let mut rows = statement.query([])?;
    let mut highest = None;
    while let Some(row) = rows.next()? {
        if let Ok(counter) = row.get::<_, String>(0)?.parse::<u64>() {
            highest = highest.max(Some(counter));
        }
    }
    Ok(highest)
}

pub(super) fn stop_in(
    conn: &Connection,
    now: i64,
    chat: Option<(&str, &str)>,
) -> rusqlite::Result<usize> {
    // Older writers could save a target without its progress. Record the
    // stop without guessing how much of such a wrap-up was done.
    let mut fallback = Wrapup::new(now, 1, 0);
    fallback.end(Ending::BackupRestored, now);
    let fallback = serde_json::to_string(&fallback).expect("a wrap-up status serializes");
    // End the wrap-up rather than pause its timer: otherwise a chat opened
    // later can still pick up the old target. The target's absence also makes
    // a second startup before acknowledgement leave the recorded reason alone.
    let mut args: Vec<&dyn ToSql> = vec![&fallback];
    let scope = if let Some((ref harness, ref session)) = chat {
        args.extend([harness as &dyn ToSql, session as &dyn ToSql]);
        " AND harness = ?2 AND session = ?3"
    } else {
        ""
    };
    conn.execute(
        &format!("UPDATE sessions SET state = json_remove(json_set(state, '$.summarizer_status', json_set(
            CASE WHEN json_type(state, '$.summarizer_status') = 'object'
                 THEN json_extract(state, '$.summarizer_status') ELSE '{{}}' END,
            '$.wrapup', json_set(
               CASE WHEN json_type(state, '$.summarizer_status.wrapup') = 'object'
                    THEN json_extract(state, '$.summarizer_status.wrapup') ELSE ?1 END,
               '$.end', json_extract(?1, '$.end')))),
            '$.wrapup_target', '$.wrapup_retry')
         WHERE CASE WHEN json_valid(state) THEN
           json_type(state, '$.wrapup_target') = 'object'
           AND json_extract(state, '$.wrapup_retry.stopped') = 0
          ELSE 0 END{scope}"),
        args.as_slice(),
    )
}
