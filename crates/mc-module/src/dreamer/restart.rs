//! Recovery for a cron run whose task can plan again from committed work.

use rusqlite::{params, Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{cron, store, tasks};
use store::{Due, OwnerKey};

pub(super) const DELAY_MS: i64 = 120_000;
const MAX_RESUMES: i64 = 2;

/// A kind must already keep a durable position for the work it applies.
pub(super) fn eligible(kind: &str) -> bool {
    matches!(
        kind,
        tasks::classify::KIND
            | tasks::compress_cues::KIND
            | tasks::maintain_docs::KIND
            | tasks::map_memories::KIND
            | tasks::reflect_events::KIND
            | tasks::verify::VERIFY
    )
}

/// The first entry in `batches_json` has no model, so even readers from
/// before restart recovery don't show it as a batch. A normal finish
/// replaces it; for an account wait the last entry keeps the existing link.
#[derive(Deserialize, Serialize)]
struct Header {
    scheduled_run: ScheduledRun,
}

#[derive(Deserialize, Serialize)]
struct ScheduledRun {
    schedule: String,
    due_at: i64,
    predecessor: Option<i64>,
    holder: String,
    /// When startup made this exact slot due again. A schedule edit or
    /// settlement must not pick up a previous occurrence's budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resume_at: Option<i64>,
}

pub(super) fn start_run(
    conn: &mut Connection,
    due: &Due,
    kind: &str,
    profile: &str,
    now: i64,
    holder: &str,
) -> rusqlite::Result<i64> {
    if !eligible(kind) {
        return store::start_run(conn, &due.owner, &due.task, kind, profile, now);
    }
    // The owner lock is already held. Use one transaction so the predecessor
    // and the new row describe the same schedule snapshot.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let predecessor = store::resume_predecessor(&tx, due, None, true)?;
    let batches = serde_json::to_string(&[Header {
        scheduled_run: ScheduledRun {
            schedule: due.schedule.clone(),
            due_at: due.next_due_at,
            predecessor,
            holder: holder.to_owned(),
            resume_at: None,
        },
    }])
    .expect("a scheduled run header contains only strings and integers");
    tx.execute(
        "INSERT INTO dream_task_runs(task, kind, level, owner_id, profile, started_at, batches_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![due.task, kind, due.owner.level, due.owner.owner_id, profile, now, batches],
    )?;
    let id = tx.last_insert_rowid();
    tx.commit()?;
    Ok(id)
}

fn header(batches: Option<&str>) -> Option<ScheduledRun> {
    let entries: Vec<Value> = serde_json::from_str(batches?).ok()?;
    serde_json::from_value::<Header>(entries.into_iter().next()?)
        .ok()
        .map(|header| header.scheduled_run)
}

pub(super) fn is_retry(batches: Option<&str>, due: &Due) -> bool {
    header(batches)
        .is_some_and(|run| run.schedule == due.schedule && run.resume_at == Some(due.next_due_at))
}

/// `None` for a run that did not open a cron journal (including Run Now).
pub(super) fn journal_predecessor(
    conn: &Connection,
    run: i64,
) -> rusqlite::Result<Option<Option<i64>>> {
    let batches: Option<String> = conn.query_row(
        "SELECT batches_json FROM dream_task_runs WHERE id = ?1",
        [run],
        |row| row.get(0),
    )?;
    Ok(header(batches.as_deref()).map(|run| run.predecessor))
}

/// Checkpoint observed spend before applying a reply. This is bookkeeping,
/// not a task write: it can count an answer discarded by the role fence,
/// but it cannot write to a run this process no longer owns.
pub(super) fn checkpoint(
    conn: &Connection,
    run: i64,
    holder: &str,
    input: u64,
    output: u64,
    now: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE dream_task_runs AS r SET input_tokens = ?3, output_tokens = ?4
          WHERE r.id = ?1 AND r.ended_at IS NULL
            AND EXISTS (SELECT 1 FROM dream_locks l
                         WHERE l.level = r.level AND l.owner_id = r.owner_id
                           AND l.task = r.task AND l.holder = ?2 AND l.expires_at > ?5)",
        params![run, holder, input as i64, output as i64, now],
    )?;
    Ok(())
}

pub(super) struct History {
    pub tokens: u64,
    pub interruptions: i64,
    pub last_waited: bool,
}

/// Follow only links to earlier runs of the same owner and task. Waits
/// contribute usage but don't count toward the interruption limit.
pub(super) fn history(
    conn: &Connection,
    owner: &OwnerKey,
    task: &str,
    prior: i64,
) -> rusqlite::Result<History> {
    conn.query_row(
        "WITH RECURSIVE lineage(id, outcome, spent, predecessor) AS (
            SELECT id, outcome, input_tokens + output_tokens,
                   CASE outcome WHEN 'waiting' THEN json_extract(batches_json, '$[#-1].resumed_run')
                       ELSE json_extract(batches_json, '$[0].scheduled_run.predecessor') END
              FROM dream_task_runs WHERE id = ?1 AND level = ?2 AND owner_id = ?3 AND task = ?4
               AND outcome IN ('waiting', 'interrupted')
            UNION ALL
            SELECT r.id, r.outcome, r.input_tokens + r.output_tokens,
                   CASE r.outcome WHEN 'waiting' THEN json_extract(r.batches_json, '$[#-1].resumed_run')
                       ELSE json_extract(r.batches_json, '$[0].scheduled_run.predecessor') END
              FROM lineage l JOIN dream_task_runs r ON r.id = l.predecessor
             WHERE r.id < l.id AND r.level = ?2 AND r.owner_id = ?3 AND r.task = ?4
               AND r.outcome IN ('waiting', 'interrupted')
         ) SELECT COALESCE(SUM(spent), 0), COUNT(CASE WHEN outcome = 'interrupted' THEN 1 END),
                  COALESCE(MAX(CASE WHEN id = ?1 THEN outcome = 'waiting' END), 0) FROM lineage",
        params![prior, owner.level, owner.owner_id, task],
        |row| {
            Ok(History {
                tokens: crate::store::read_unsigned(row, 0)?,
                interruptions: row.get(1)?,
                last_waited: row.get(2)?,
            })
        },
    )
}

pub(super) struct Recovery {
    pub closed: usize,
    pub retries: Vec<Retry>,
    pub limited: Vec<String>,
    pub unproven: Vec<String>,
}

pub(super) struct Retry {
    pub kind: String,
    pub number: i64,
}

/// A stopped process's run and any change to its schedule are recorded
/// together. A second startup before dispatch won't move the retry later.
pub(super) fn recover(
    conn: &mut Connection,
    now: i64,
    is_gone: impl Fn(&str) -> bool,
) -> rusqlite::Result<Recovery> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let open = {
        let mut stmt = tx.prepare(
            "SELECT id, kind, level, owner_id, task, batches_json FROM dream_task_runs r
              WHERE ended_at IS NULL AND batches_json IS NOT NULL AND NOT EXISTS (
                SELECT 1 FROM dream_task_runs newer WHERE newer.id > r.id
                 AND newer.level = r.level AND newer.owner_id = r.owner_id AND newer.task = r.task
              )",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                OwnerKey {
                    level: row.get(2)?,
                    owner_id: row.get(3)?,
                },
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut retries = Vec::new();
    let mut limited = Vec::new();
    let mut unproven = Vec::new();
    for (id, kind, owner, task, batches) in open {
        let Some(run) = header(Some(&batches)).filter(|_| eligible(&kind)) else {
            continue;
        };
        let gone = cfg!(unix) && is_gone(&run.holder);
        if cfg!(unix) && !gone {
            // A live writer must still be able to settle the due time it
            // claimed. PID reuse and inconclusive probes leave it alone too.
            if store::schedule_of(&tx, &owner, &task)?.is_some_and(|due| {
                !due.schedule.is_empty()
                    && due.schedule == run.schedule
                    && due.next_due_at == run.due_at
            }) {
                unproven.push(kind);
            }
            continue;
        }
        let interruptions = run
            .predecessor
            .map(|prior| history(&tx, &owner, &task, prior))
            .transpose()?
            .map_or(0, |history| history.interruptions);
        let retry = interruptions < MAX_RESUMES;
        let next = if retry {
            Some(now.saturating_add(DELAY_MS))
        } else {
            cron::next_due(&run.schedule, now)
        };
        let matched = tx.execute(
            "UPDATE dream_schedules SET next_due_at = ?6
              WHERE level = ?1 AND owner_id = ?2 AND task = ?3 AND schedule != ''
                AND schedule = ?4 AND next_due_at = ?5",
            params![
                owner.level,
                owner.owner_id,
                task,
                run.schedule,
                run.due_at,
                next
            ],
        )?;
        if matched == 0 {
            continue;
        }
        if gone {
            tx.execute(
                "DELETE FROM dream_locks WHERE level = ?1 AND owner_id = ?2 AND task = ?3 AND holder = ?4",
                params![owner.level, owner.owner_id, task, run.holder],
            )?;
        }
        if retry {
            tx.execute(
                "UPDATE dream_task_runs SET batches_json = json_set(batches_json, '$[0].scheduled_run.resume_at', ?2)
                  WHERE id = ?1",
                params![id, next],
            )?;
            retries.push(Retry {
                kind,
                number: interruptions + 1,
            });
        } else {
            limited.push(kind);
        }
    }
    let closed = store::close_interrupted(&tx, now)?;
    tx.commit()?;
    Ok(Recovery {
        closed,
        retries,
        limited,
        unproven,
    })
}

pub(super) fn holder_is_gone(holder: &str) -> bool {
    #[cfg(unix)]
    if let Some(pid) = holder
        .strip_prefix("ck-mc:")
        .and_then(|pid| pid.parse::<nix::libc::pid_t>().ok())
        .filter(|pid| *pid > 0)
    {
        // A probe that sends no signal distinguishes a missing process from
        // an inconclusive answer such as permission denied.
        return nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None)
            == Err(nix::errno::Errno::ESRCH);
    }
    #[cfg(not(unix))]
    let _ = holder;
    false
}

#[cfg(test)]
#[path = "restart_tests.rs"]
pub(super) mod tests;
