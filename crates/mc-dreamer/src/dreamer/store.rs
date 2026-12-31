//! The dreamer's own rows in `mc.db` (migration 107): each owner's
//! task schedules, the lock an owner's writer holds, and one record per
//! task run. Since migration 112 a run's record also names the role leases
//! its latest batch was sent under, with their generations, which is the
//! journal a run's lease fencing checks ([`journal_leases`]).
//!
//! An owner is a `(level, owner_id)` pair, the same pair memories are kept
//! under, so a task scheduled for a project and the memories it changes name
//! the project the same way.

use std::collections::BTreeSet;

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::Value;

use super::{cron, restart};

/// Whose memories a schedule, lock or run concerns.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct OwnerKey {
    pub level: String,
    pub owner_id: String,
}

impl OwnerKey {
    pub fn project(id: &str) -> Self {
        Self {
            level: "project".into(),
            owner_id: id.into(),
        }
    }

    /// The person's own memories: the global level, owned by `self`, as the
    /// memories table keeps them.
    pub fn global() -> Self {
        Self {
            level: "global".into(),
            owner_id: "self".into(),
        }
    }

    /// The memories a workspace shares, owned by the workspace's id.
    pub fn workspace(id: &str) -> Self {
        Self {
            level: "workspace".into(),
            owner_id: id.into(),
        }
    }
}

/// A schedule that is due.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Due {
    pub owner: OwnerKey,
    pub task: String,
    pub schedule: String,
    pub next_due_at: i64,
    pub failures: i64,
    pub watermark: Option<Value>,
}

impl Due {
    pub(super) fn spend_work(&self) -> mc_db::spend_restrictions::Key {
        mc_db::spend_restrictions::Key::nightly(&self.owner.level, &self.owner.owner_id, &self.task)
    }
}

/// Make sure `task` has a schedule row for `owner` under `schedule`.
///
/// A new row is due at the schedule's next slot after `now`. A row whose
/// schedule changed is moved to the new schedule's next slot, so an edited
/// setting takes effect without waiting out the old one. A task switched off
/// (an empty schedule) keeps its row with no due time, and its resume point.
pub fn ensure_schedule(
    conn: &Connection,
    owner: &OwnerKey,
    task: &str,
    schedule: &str,
    now: i64,
) -> rusqlite::Result<()> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT schedule FROM dream_schedules WHERE level = ?1 AND owner_id = ?2 AND task = ?3",
            params![owner.level, owner.owner_id, task],
            |row| row.get(0),
        )
        .optional()?;
    match stored {
        Some(stored) if stored == schedule => Ok(()),
        Some(_) => conn
            .execute(
                "UPDATE dream_schedules SET schedule = ?4, next_due_at = ?5
                  WHERE level = ?1 AND owner_id = ?2 AND task = ?3",
                params![
                    owner.level,
                    owner.owner_id,
                    task,
                    schedule,
                    cron::next_due(schedule, now)
                ],
            )
            .map(drop),
        None => conn
            .execute(
                "INSERT INTO dream_schedules(level, owner_id, task, schedule, next_due_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    owner.level,
                    owner.owner_id,
                    task,
                    schedule,
                    cron::next_due(schedule, now)
                ],
            )
            .map(drop),
    }
}

/// The schedules due at `now`, oldest due time first.
pub fn due(conn: &Connection, now: i64) -> rusqlite::Result<Vec<Due>> {
    conn.prepare(
        "SELECT level, owner_id, task, schedule, next_due_at, failures, watermark_json
           FROM dream_schedules
          WHERE next_due_at IS NOT NULL AND next_due_at <= ?1
          ORDER BY next_due_at, level, owner_id, task",
    )?
    .query_map([now], |row| {
        let watermark: Option<String> = row.get(6)?;
        Ok(Due {
            owner: OwnerKey {
                level: row.get(0)?,
                owner_id: row.get(1)?,
            },
            task: row.get(2)?,
            schedule: row.get(3)?,
            next_due_at: row.get(4)?,
            failures: row.get(5)?,
            watermark: watermark.and_then(|text| serde_json::from_str(&text).ok()),
        })
    })?
    .collect()
}

/// Scheduled projects whose most recent open chat was used since `cutoff`.
pub(super) fn recently_used_projects(
    conn: &Connection,
    cutoff: i64,
) -> rusqlite::Result<BTreeSet<String>> {
    // At least one open chat at or after the cutoff is equivalent to taking
    // the maximum timestamp per project. Starting from schedules lets SQLite
    // look up chats by project instead of scanning everyone's chat history.
    conn.prepare_cached(&format!(
        "SELECT scheduled.owner_id
           FROM (SELECT DISTINCT owner_id FROM dream_schedules
                  WHERE level = 'project' AND schedule <> '') scheduled
          WHERE EXISTS (SELECT 1 FROM session_projects p
                         WHERE p.project_path = scheduled.owner_id AND p.updated_at >= ?1
                           AND NOT {}
                           AND NOT EXISTS (SELECT 1 FROM project_removal_chats r
                                           WHERE r.session = p.session_id AND r.state = 'started'))",
        mc_db::closed_chats::closed_sql("p.session_id"),
    ))?
    .query_map([cutoff], |row| row.get(0))?
    .collect()
}

/// Whether the schedule still points to the slot returned by [`due`].
pub(super) fn same_slot(conn: &Connection, due: &Due) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM dream_schedules
          WHERE level = ?1 AND owner_id = ?2 AND task = ?3
            AND schedule = ?4 AND next_due_at = ?5)",
        params![
            due.owner.level,
            due.owner.owner_id,
            due.task,
            due.schedule,
            due.next_due_at,
        ],
        |row| row.get(0),
    )
}

/// How a run left its schedule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Settled {
    /// It ran (whether or not it changed anything): due at the next slot.
    Ran {
        status: &'static str,
    },
    /// It failed: due at the next slot, with one more failure counted.
    Failed {
        error: String,
    },
    /// An account or routing named a time to ask again: due then, or at the
    /// next slot if that comes first. Nothing is counted against the task.
    Waiting {
        until: i64,
        reason: String,
    },
    OwnAppWait {
        until: i64,
        reason: String,
    },
    /// There is nothing a timer can change; Setup can reopen the schedule.
    OwnAppHold {
        reason: String,
    },
    /// It couldn't start here (its evidence is missing on this machine, or
    /// another computer holds the role): due at the next slot. A task that
    /// only finds its owner locked is not skipped: its slot stays due.
    Skipped {
        reason: super::skip::Reason,
    },
}

/// Record how a run of `task` for `owner` ended, and when it is due next.
/// The engine settles the slot it read instead ([`settle_slot`]).
#[cfg(test)]
pub fn settle(
    conn: &Connection,
    owner: &OwnerKey,
    task: &str,
    settled: &Settled,
    watermark: Option<&Value>,
    now: i64,
) -> rusqlite::Result<()> {
    let schedule: Option<String> = conn
        .query_row(
            "SELECT schedule FROM dream_schedules WHERE level = ?1 AND owner_id = ?2 AND task = ?3",
            params![owner.level, owner.owner_id, task],
            |row| row.get(0),
        )
        .optional()?;
    let Some(schedule) = schedule else {
        return Ok(());
    };
    let settlement = Settlement::of(&schedule, settled, now);
    conn.execute(
        &format!(
            "UPDATE dream_schedules
                SET last_status = ?4, last_error = ?5, next_due_at = ?6, failures = {},
                    last_run_at = CASE WHEN ?7 THEN ?8 ELSE last_run_at END,
                    watermark_json = COALESCE(?9, watermark_json)
              WHERE level = ?1 AND owner_id = ?2 AND task = ?3",
            settlement.failures
        ),
        params![
            owner.level,
            owner.owner_id,
            task,
            settlement.status,
            settlement.error.as_deref(),
            settlement.next_due,
            settlement.ran,
            now,
            watermark.map(Value::to_string)
        ],
    )
    .map(drop)
}

/// What settling a slot of `schedule` as `settled` at `now` writes: the
/// status and error, the next due time, how the failure count changes (an
/// SQL expression over the stored count), and whether it counts as a run.
struct Settlement<'a> {
    status: &'a str,
    error: Option<std::borrow::Cow<'a, str>>,
    next_due: Option<i64>,
    failures: &'static str,
    ran: bool,
}

impl<'a> Settlement<'a> {
    fn of(schedule: &str, settled: &'a Settled, now: i64) -> Self {
        let next_slot = cron::next_due(schedule, now);
        let (status, error, next_due, failures) = match settled {
            Settled::Ran { status } => (*status, None, next_slot, "0"),
            Settled::Failed { error } => (
                "failed",
                Some(error.as_str().into()),
                next_slot,
                "failures + 1",
            ),
            Settled::Waiting { until, reason } => (
                "waiting",
                Some(reason.as_str().into()),
                (!schedule.trim().is_empty())
                    .then(|| next_slot.map_or(*until, |slot| slot.min(*until))),
                "failures",
            ),
            Settled::OwnAppWait { until, reason } => (
                "waiting",
                Some(reason.as_str().into()),
                (!schedule.trim().is_empty()).then_some(*until),
                "failures",
            ),
            Settled::OwnAppHold { reason } => {
                ("waiting", Some(reason.as_str().into()), None, "failures")
            }
            Settled::Skipped { reason } => (
                "skipped",
                Some(reason.person().into()),
                next_slot,
                "failures",
            ),
        };
        Self {
            status,
            error,
            next_due,
            failures,
            ran: matches!(settled, Settled::Ran { .. } | Settled::Failed { .. }),
        }
    }
}

/// If this task is held without a retry timer, which app's Setup can release
/// it. A later settled slot supersedes a hold from an older run.
pub fn own_app_setup_wait(
    conn: &Connection,
    owner: &OwnerKey,
    task: &str,
) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT (SELECT json_extract(r.batches_json, '$[#-1].own_app_setup')
                   FROM dream_task_runs r
                  WHERE r.level = s.level AND r.owner_id = s.owner_id AND r.task = s.task
                  ORDER BY r.id DESC LIMIT 1)
           FROM dream_schedules s
          WHERE s.level = ?1 AND s.owner_id = ?2 AND s.task = ?3
            AND s.last_status = 'waiting' AND s.next_due_at IS NULL",
        params![owner.level, owner.owner_id, task],
        |row| row.get::<_, Option<String>>(0),
    )
    .optional()
    .map(Option::flatten)
}

/// A report from one app cannot release another app's hold. A notice opens
/// a closed app; Setup can also release a hold for its model entries.
/// An unscheduled task can still be started by hand instead of at a tick.
pub fn rearm_own_app_waits(
    conn: &Connection,
    harness: &str,
    setup: bool,
    now: i64,
) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE dream_schedules AS s SET next_due_at = ?3
          WHERE s.level = 'project' AND s.last_status = 'waiting'
            AND (s.next_due_at IS NULL OR s.next_due_at > ?3) AND trim(s.schedule) <> ''
            AND (SELECT CASE WHEN ?2 OR json_extract(r.batches_json, '$[#-1].code') = 'app_closed'
                             THEN json_extract(r.batches_json, '$[#-1].own_app_setup') END
                   FROM dream_task_runs r
                  WHERE r.level = s.level AND r.owner_id = s.owner_id AND r.task = s.task
                  ORDER BY r.id DESC LIMIT 1) = ?1",
        params![harness, setup, now],
    )
}

/// A model that a person has just chosen, or allowed to run without a known
/// price, counts for every app. A closed app stays held: a changed setting
/// doesn't open it.
pub fn rearm_settings_waits(conn: &Connection, now: i64) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE dream_schedules AS s SET next_due_at = ?1
          WHERE s.level = 'project' AND s.last_status = 'waiting'
            AND (s.next_due_at IS NULL OR s.next_due_at > ?1) AND trim(s.schedule) <> ''
            AND (SELECT json_extract(r.batches_json, '$[#-1].own_app_setup') IS NOT NULL
                        AND json_extract(r.batches_json, '$[#-1].code') IS NOT 'app_closed'
                   FROM dream_task_runs r
                  WHERE r.level = s.level AND r.owner_id = s.owner_id AND r.task = s.task
                  ORDER BY r.id DESC LIMIT 1)",
        [now],
    )
}

pub(super) fn closed_app_holds(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    conn.prepare(
        "SELECT DISTINCT (SELECT CASE WHEN json_extract(r.batches_json, '$[#-1].code') = 'app_closed'
                                      THEN json_extract(r.batches_json, '$[#-1].own_app_setup') END
                           FROM dream_task_runs r
                          WHERE r.level = s.level AND r.owner_id = s.owner_id AND r.task = s.task
                          ORDER BY r.id DESC LIMIT 1) AS app
           FROM dream_schedules s WHERE s.level = 'project' AND trim(s.schedule) <> ''
             AND s.last_status = 'waiting' AND s.next_due_at IS NULL AND app IS NOT NULL",
    )?.query_map([], |row| row.get(0))?.collect()
}

fn deleted_app_chat_key(chat: &cortexkit_role_compaction::read::SessionRef) -> String {
    format!(
        "dreamer.app_chat_deleted.{}",
        serde_json::json!([chat.harness, chat.session])
    )
}

pub(super) fn app_chat_deleted(
    conn: &Connection,
    chat: &cortexkit_role_compaction::read::SessionRef,
) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM context_store_meta WHERE key = ?1)",
        [deleted_app_chat_key(chat)],
        |row| row.get(0),
    )
}

pub(super) fn record_app_deletion(
    conn: &Connection,
    chat: &cortexkit_role_compaction::read::SessionRef,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO context_store_meta(key, value) VALUES (?1, '1')",
        [deleted_app_chat_key(chat)],
    )?;
    Ok(())
}

/// [`settle`] the slot `due` was read at, in one conditional statement that
/// names that slot: the owner, the task, the schedule and the due time it
/// had. A slot is settled once: when it was settled since (a later round
/// skipped it while its run was in progress, or another process settled
/// it), the statement changes no row and that result stands. Because the
/// check and the update are one statement, two settlers of the same slot,
/// in this process or in two processes sharing the store, can't both pass
/// the check. True when this settled it.
pub fn settle_slot(
    conn: &Connection,
    due: &Due,
    settled: &Settled,
    watermark: Option<&Value>,
    now: i64,
) -> rusqlite::Result<bool> {
    settle_slot_with(
        conn,
        due,
        Settlement::of(&due.schedule, settled, now),
        watermark,
        now,
    )
}

fn settle_slot_with(
    conn: &Connection,
    due: &Due,
    settlement: Settlement<'_>,
    watermark: Option<&Value>,
    now: i64,
) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        &format!(
            "UPDATE dream_schedules
                SET last_status = ?4, last_error = ?5, next_due_at = ?6, failures = {},
                    last_run_at = CASE WHEN ?7 THEN ?8 ELSE last_run_at END,
                    watermark_json = COALESCE(?9, watermark_json)
              WHERE level = ?1 AND owner_id = ?2 AND task = ?3
                AND schedule = ?10 AND next_due_at = ?11",
            settlement.failures
        ),
        params![
            due.owner.level,
            due.owner.owner_id,
            due.task,
            settlement.status,
            settlement.error.as_deref(),
            settlement.next_due,
            settlement.ran,
            now,
            watermark.map(Value::to_string),
            due.schedule,
            due.next_due_at,
        ],
    )?;
    Ok(changed == 1)
}

/// A finished row and its next due time must become visible together. When
/// a task stopped because its model account hit a limit, the run that goes
/// on with it reads both to carry forward the tokens already used. Return
/// the next due time only if this run settled the slot.
pub fn finish_slot(
    conn: &mut Connection,
    due: &Due,
    run: i64,
    end: &RunEnd,
    settled: &Settled,
    now: i64,
    holder: &str,
) -> rusqlite::Result<Option<i64>> {
    // The clock can move back during a run. Look past the occurrence the
    // run served, while keeping the actual finish time in the journal.
    let after = match settled {
        Settled::Ran { .. } | Settled::Failed { .. } => now.max(due.next_due_at),
        _ => now,
    };
    finish_run_slot(
        conn,
        due,
        run,
        end,
        Settlement::of(&due.schedule, settled, after),
        now,
        holder,
    )
}

/// A manual run started before its slot does not consume that occurrence.
pub(super) fn finish_early_slot(
    conn: &mut Connection,
    due: &Due,
    run: i64,
    end: &RunEnd,
    settled: &Settled,
    now: i64,
    holder: &str,
) -> rusqlite::Result<Option<i64>> {
    finish_run_slot(
        conn,
        due,
        run,
        end,
        Settlement::of(&due.schedule, settled, now),
        now,
        holder,
    )
}

fn finish_run_slot(
    conn: &mut Connection,
    due: &Due,
    run: i64,
    end: &RunEnd,
    mut settlement: Settlement<'_>,
    now: i64,
    holder: &str,
) -> rusqlite::Result<Option<i64>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(due) = restart::finish_claim(&tx, due, run, holder, now)? else {
        return Ok(None);
    };
    finish_run(&tx, run, end, now)?;
    if end.outcome == "lease_lost" {
        settlement.next_due = Some(due.next_due_at);
    }
    let next_due = settlement.next_due;
    let changed = settle_slot_with(&tx, &due, settlement, None, now)?;
    if changed && completed_model_work(end) {
        due.spend_work().remove_from(&tx)?;
    }
    tx.commit()?;
    Ok(changed.then_some(next_due).flatten())
}

fn completed_model_work(end: &RunEnd) -> bool {
    // A task can finish without any model work, or accept a batch and still
    // stop before it completes. Neither clears the spending restriction.
    matches!(end.outcome.as_str(), "applied" | "nothing_to_do")
        && end
            .batches
            .iter()
            .any(|batch| batch["child"].is_string() && batch.get("error").is_none())
}

/// Take `owner`'s lock for `holder` until `expires_at`. Free, lapsed, or
/// already this holder's: taken. Held by another writer and unexpired:
/// `false`, and nothing changes.
pub fn lock(
    conn: &mut Connection,
    owner: &OwnerKey,
    holder: &str,
    task: &str,
    now: i64,
    expires_at: i64,
) -> rusqlite::Result<bool> {
    lock_all(
        conn,
        std::slice::from_ref(owner),
        holder,
        task,
        now,
        expires_at,
    )
}

/// `owners` in the one order every run that takes several locks takes them
/// in: the person's, then workspaces', then projects', each by id. A run
/// that writes a project's memories and its workspace's (the workspace
/// lift) thus always takes the workspace's lock before the project's, as a
/// run of the workspace's own memories does.
pub fn lock_order(owners: &[OwnerKey]) -> Vec<OwnerKey> {
    let rank = |owner: &OwnerKey| match owner.level.as_str() {
        "global" => 0,
        "workspace" => 1,
        "project" => 2,
        _ => 3,
    };
    let mut ordered = owners.to_vec();
    ordered.sort_by(|a, b| {
        rank(a)
            .cmp(&rank(b))
            .then_with(|| a.owner_id.cmp(&b.owner_id))
    });
    ordered.dedup();
    ordered
}

/// Take the lock of every owner in `owners` for `holder` until `expires_at`,
/// all or none, in [`lock_order`], in one transaction. When another writer
/// holds any of them, nothing is taken and the answer is `false`. Because
/// no run ever holds one of several locks while waiting for another, and
/// every run takes them in the same order, two runs that each want the same
/// two owners can't each end up holding one.
pub fn lock_all(
    conn: &mut Connection,
    owners: &[OwnerKey],
    holder: &str,
    task: &str,
    now: i64,
    expires_at: i64,
) -> rusqlite::Result<bool> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let ordered = lock_order(owners);
    for owner in &ordered {
        let held: Option<(String, i64)> = tx
            .query_row(
                "SELECT holder, expires_at FROM dream_locks WHERE level = ?1 AND owner_id = ?2",
                params![owner.level, owner.owner_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((other, until)) = held {
            if other != holder && until > now {
                return Ok(false);
            }
        }
    }
    for owner in &ordered {
        tx.execute(
            "INSERT INTO dream_locks(level, owner_id, holder, task, acquired_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(level, owner_id) DO UPDATE
                SET holder = excluded.holder, task = excluded.task,
                    acquired_at = excluded.acquired_at, expires_at = excluded.expires_at",
            params![owner.level, owner.owner_id, holder, task, now, expires_at],
        )?;
    }
    tx.commit()?;
    Ok(true)
}

/// Extend `holder`'s lock on `owner`. `false` when it no longer holds it:
/// another writer took it after it lapsed, and this run must stop writing.
pub fn renew(
    conn: &Connection,
    owner: &OwnerKey,
    holder: &str,
    expires_at: i64,
) -> rusqlite::Result<bool> {
    conn.execute(
        "UPDATE dream_locks SET expires_at = ?4 WHERE level = ?1 AND owner_id = ?2 AND holder = ?3",
        params![owner.level, owner.owner_id, holder, expires_at],
    )
    .map(|changed| changed == 1)
}

/// Extend `holder`'s lock on every owner of `owners`. `false` when it no
/// longer holds one of them: the run must stop writing.
pub fn renew_all(
    conn: &Connection,
    owners: &[OwnerKey],
    holder: &str,
    expires_at: i64,
) -> rusqlite::Result<bool> {
    for owner in owners {
        if !renew(conn, owner, holder, expires_at)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Release `holder`'s lock on `owner`, if it still holds it.
pub fn unlock(conn: &Connection, owner: &OwnerKey, holder: &str) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM dream_locks WHERE level = ?1 AND owner_id = ?2 AND holder = ?3",
        params![owner.level, owner.owner_id, holder],
    )
    .map(drop)
}

/// Release `holder`'s locks on `owners` that it still holds, in the reverse
/// of [`lock_order`].
pub fn unlock_all(conn: &Connection, owners: &[OwnerKey], holder: &str) -> rusqlite::Result<()> {
    for owner in lock_order(owners).iter().rev() {
        unlock(conn, owner, holder)?;
    }
    Ok(())
}

/// Make `task` of `owner` due at `at`, whatever slot it was due at, when its
/// schedule is on. `false` when it has no schedule row or the settings
/// switch it off. Once that run settles, the schedule's own slots apply
/// again ([`settle`]).
pub fn due_at(conn: &Connection, owner: &OwnerKey, task: &str, at: i64) -> rusqlite::Result<bool> {
    conn.execute(
        "UPDATE dream_schedules SET next_due_at = ?4
          WHERE level = ?1 AND owner_id = ?2 AND task = ?3 AND schedule != ''",
        params![owner.level, owner.owner_id, task, at],
    )
    .map(|changed| changed == 1)
}

/// A started run's record. Returns its id, which names the history rows it
/// writes and, with its start time, its child sessions ([`runner_name`]).
pub fn start_run(
    conn: &Connection,
    owner: &OwnerKey,
    task: &str,
    kind: &str,
    profile: &str,
    now: i64,
) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO dream_task_runs(task, kind, level, owner_id, profile, started_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![task, kind, owner.level, owner.owner_id, profile, now],
    )?;
    Ok(conn.last_insert_rowid())
}

/// What the runner knows a run by, in the names of its child sessions. The
/// ids count on from an older value after a backup is restored, and a runner
/// can still know the child of the run that had the same id before. The start
/// time keeps the two apart.
pub(super) fn runner_name(conn: &Connection, run: &str) -> rusqlite::Result<String> {
    let started: Option<i64> = conn
        .query_row(
            "SELECT started_at FROM dream_task_runs WHERE id = CAST(?1 AS INTEGER)",
            [run],
            |row| row.get(0),
        )
        .optional()?;
    Ok(started.map_or_else(|| run.to_owned(), |started| format!("{run}-{started:x}")))
}

/// Memory IDs whose requests the previous run could not send successfully.
/// Keep the retry order in the run journal, not in a memory's verdict or
/// cooldown metadata.
pub(super) fn prior_request_failures(
    conn: &Connection,
    due: &Due,
    run: i64,
) -> rusqlite::Result<std::collections::HashSet<i64>> {
    conn.prepare(
        "SELECT m.value
           FROM json_each((SELECT batches_json FROM dream_task_runs
                            WHERE level = ?1 AND owner_id = ?2 AND task = ?3 AND id < ?4
                              AND ended_at IS NOT NULL ORDER BY id DESC LIMIT 1)) b,
                json_each(b.value, '$.deferred_memory_ids') m
          WHERE m.type = 'integer'",
    )?
    .query_map(
        params![due.owner.level, due.owner.owner_id, due.task, run],
        |row| row.get(0),
    )?
    .collect()
}

/// In a batch's entry of a run's record, the ids of the memories the model
/// was asked about and gave no usable answer for.
pub(super) const UNANSWERED: &str = "unanswered_memory_ids";

/// `project`'s memories that at least `tries` runs of task kind `kind` got no
/// answer for, the last of them after `since`. The runs' own records say so
/// ([`UNANSWERED`]). Runs from before the memory's text last changed don't
/// count: they asked about another text. `updated_at` can't tell, because each
/// search that finds the memory moves it, too.
pub(super) fn unanswered_since(
    conn: &Connection,
    project: &str,
    kind: &str,
    tries: i64,
    since: i64,
) -> rusqlite::Result<std::collections::HashSet<i64>> {
    conn.prepare(&format!(
        "SELECT m.id
           FROM dream_task_runs r,
                json_each(CASE WHEN json_valid(r.batches_json) THEN r.batches_json ELSE '[]' END) b,
                json_each(b.value, '$.{UNANSWERED}') asked
           JOIN memories m ON m.id = asked.value
          WHERE r.level = 'project' AND r.owner_id = ?1 AND r.kind = ?2
            AND r.ended_at IS NOT NULL
            AND r.started_at >= MAX(m.created_at, COALESCE(
                    (SELECT MAX(h.applied_at) FROM memory_history h
                      WHERE h.memory_id = m.id AND h.revision > 0
                        AND h.after_text <> h.previous_text), 0))
          GROUP BY m.id
         HAVING COUNT(DISTINCT r.id) >= ?3 AND MAX(r.ended_at) > ?4"
    ))?
    .query_map(params![project, kind, tries, since], |row| row.get(0))?
    .collect()
}

/// A primer's latest try that saved no answer.
#[derive(Clone, Copy, Debug)]
pub(super) struct UnsavedTry {
    /// When the run that tried it ended.
    pub ended_at: i64,
    /// Its place among the project's tries that saved nothing, oldest first.
    pub place: usize,
}

/// The latest try that saved no answer of each of `project`'s primers, by
/// primer id, from the records of its ended runs of task kind `kind`. A
/// primer's own row can't tell a failed try from no try at all, and a run
/// that ended early still recorded the tries it made.
pub(super) fn unsaved_primer_tries(
    conn: &Connection,
    project: &str,
    kind: &str,
) -> rusqlite::Result<std::collections::HashMap<i64, UnsavedTry>> {
    let tries: Vec<(i64, i64)> = conn
        .prepare(
            "SELECT json_extract(b.value, '$.unsaved_primer_id') AS primer, r.ended_at
               FROM dream_task_runs r, json_each(r.batches_json) b
              WHERE r.level = 'project' AND r.owner_id = ?1 AND r.kind = ?2
                AND r.ended_at IS NOT NULL AND primer IS NOT NULL
              ORDER BY r.id, b.key",
        )?
        .query_map([project, kind], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(tries
        .into_iter()
        .enumerate()
        .map(|(place, (primer, ended_at))| (primer, UnsavedTry { ended_at, place }))
        .collect())
}

pub(super) enum Predecessor {
    Waiting(i64),
    Interrupted(i64),
}

impl Predecessor {
    pub(super) fn id(self) -> i64 {
        match self {
            Self::Waiting(id) | Self::Interrupted(id) => id,
        }
    }
}

/// A wait belongs to the same occurrence only until the next cron slot.
/// An interruption must point to the exact due time set by startup instead:
/// a late restart can put that retry after the cron slot that was missed.
pub(super) fn resume_predecessor(
    conn: &Connection,
    due: &Due,
    before: Option<i64>,
    allow_interruptions: bool,
) -> rusqlite::Result<Option<Predecessor>> {
    if due.schedule.is_empty() {
        return Ok(None);
    }
    type Previous = (i64, String, i64, Option<String>, Option<String>);
    let previous: Option<Previous> = conn
        .query_row(
            "SELECT r.id, COALESCE(r.outcome, ''), COALESCE(r.ended_at, 0), s.last_status, r.batches_json
               FROM dream_schedules s JOIN dream_task_runs r USING (level, owner_id, task)
              WHERE s.level = ?1 AND s.owner_id = ?2 AND s.task = ?3
                AND (?4 IS NULL OR r.id < ?4) AND s.schedule = ?5 AND s.next_due_at = ?6
              ORDER BY r.id DESC LIMIT 1",
            params![
                due.owner.level,
                due.owner.owner_id,
                due.task,
                before,
                due.schedule,
                due.next_due_at
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )
        .optional()?;
    let Some((prior, outcome, ended_at, status, batches)) = previous else {
        return Ok(None);
    };
    let predecessor = match outcome.as_str() {
        "waiting" | "pack_changed" => (status.as_deref() == Some("waiting")
            && cron::next_due(&due.schedule, ended_at).is_none_or(|slot| due.next_due_at < slot))
        .then_some(Predecessor::Waiting(prior)),
        "interrupted" => (allow_interruptions && restart::is_retry(batches.as_deref(), due))
            .then_some(Predecessor::Interrupted(prior)),
        _ => None,
    };
    Ok(predecessor)
}

pub(super) struct RunBudget {
    pub journaled: bool,
    pub carry: Option<(i64, u64)>,
    pub last_waited: bool,
}

/// Tokens belong to the run that spent them. Follow predecessor links so
/// each paid batch is counted once across waits and interruptions.
pub(super) fn resumed_budget(
    conn: &Connection,
    due: &Due,
    run: i64,
) -> rusqlite::Result<RunBudget> {
    let journal = restart::journal_predecessor(conn, run)?;
    let prior = match journal {
        Some(Some(_))
            if !same_slot(conn, due)? && !restart::same_redirected_slot(conn, due, run)? =>
        {
            None
        }
        Some(prior) => prior,
        None => resume_predecessor(conn, due, Some(run), false)?.map(Predecessor::id),
    };
    let history = prior
        .map(|prior| restart::history(conn, &due.owner, &due.task, prior))
        .transpose()?;
    Ok(RunBudget {
        journaled: journal.is_some(),
        carry: prior.zip(history.as_ref().map(|history| history.tokens)),
        last_waited: history.is_some_and(|history| history.last_waited),
    })
}

/// The schedule row of `task` for `owner`, due or not.
pub fn schedule_of(
    conn: &Connection,
    owner: &OwnerKey,
    task: &str,
) -> rusqlite::Result<Option<Due>> {
    conn.query_row(
        "SELECT schedule, next_due_at, failures, watermark_json FROM dream_schedules
          WHERE level = ?1 AND owner_id = ?2 AND task = ?3",
        params![owner.level, owner.owner_id, task],
        |row| {
            let watermark: Option<String> = row.get(3)?;
            Ok(Due {
                owner: owner.clone(),
                task: task.to_owned(),
                schedule: row.get(0)?,
                next_due_at: row.get::<_, Option<i64>>(1)?.unwrap_or(0),
                failures: row.get(2)?,
                watermark: watermark.and_then(|text| serde_json::from_str(&text).ok()),
            })
        },
    )
    .optional()
}

/// Who holds `owner`'s lock at `now`, and for which task. A lapsed lock is
/// held by no one.
pub fn lock_holder(
    conn: &Connection,
    owner: &OwnerKey,
    now: i64,
) -> rusqlite::Result<Option<(String, String)>> {
    conn.query_row(
        "SELECT holder, task FROM dream_locks
          WHERE level = ?1 AND owner_id = ?2 AND expires_at > ?3",
        params![owner.level, owner.owner_id, now],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
}

/// Version inputs shared by a manual run of one task or all project tasks.
pub fn manual_run_state(conn: &Connection, owner: &OwnerKey, now: i64) -> rusqlite::Result<Value> {
    let held = lock_holder(conn, owner, now)?.is_some();
    let newest: Option<i64> = conn
        .query_row(
            "SELECT id FROM dream_task_runs WHERE level = ?1 AND owner_id = ?2
              ORDER BY id DESC LIMIT 1",
            params![owner.level, owner.owner_id],
            |row| row.get(0),
        )
        .optional()?;
    let schedules: Vec<Value> = conn
        .prepare(
            "SELECT task, schedule, next_due_at, failures FROM dream_schedules
              WHERE level = ?1 AND owner_id = ?2 ORDER BY task",
        )?
        .query_map(params![owner.level, owner.owner_id], |row| {
            Ok(serde_json::json!([
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, i64>(3)?,
            ]))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(serde_json::json!({"held":held, "newest":newest, "schedules":schedules}))
}

/// How a run ended, for its record.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunEnd {
    /// `applied`, `nothing_to_do`, `waiting`, `failed`, `budget_stopped`,
    /// `lock_lost`, `lease_lost` (its role's lease lapsed, was withdrawn,
    /// or is older than one the journal has seen, before a batch),
    /// `handed_back` (another computer asked for its role, so it started no
    /// batch after the one in flight), or `skipped` (see [`Self::skip`]).
    pub outcome: String,
    pub failure_class: Option<String>,
    pub error: Option<String>,
    pub(crate) skip_reason: Option<super::skip::Reason>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub proposed: usize,
    pub applied: usize,
    pub dropped: Vec<super::dropped::Dropped>,
    /// One entry per message sent: model, runner, child session and tokens.
    pub batches: Vec<Value>,
    /// An initial unpinned route selection stopped the run before admission.
    /// Kept only in memory; the journal does not distinguish routing phases.
    pub(crate) pre_admission_route_wait: bool,
    /// The run panicked, so `batches` and the token counts here are empty. The
    /// run's row keeps the ones the run recorded there while it went.
    pub(crate) panicked: bool,
}

impl RunEnd {
    #[cfg(feature = "test-support")]
    pub fn from_applied_for_test(applied: &super::task::Applied) -> Self {
        Self {
            outcome: "applied".into(),
            proposed: applied.proposed,
            applied: applied.applied,
            dropped: applied.dropped.clone(),
            ..Self::default()
        }
    }

    pub(super) fn skip(&mut self, reason: super::skip::Reason) {
        self.outcome = "skipped".into();
        self.failure_class = None;
        self.error = None;
        self.skip_reason = Some(reason);
    }

    pub(super) fn recorded_error(&self) -> Option<std::borrow::Cow<'_, str>> {
        if self.outcome == "skipped" {
            return self
                .skip_reason
                .as_ref()
                .map(|reason| reason.person().into());
        }
        self.error.as_deref().map(Into::into)
    }
}

pub fn finish_run(conn: &Connection, id: i64, end: &RunEnd, now: i64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE dream_task_runs
            SET ended_at = ?2, outcome = ?3, failure_class = ?4, error = ?5,
                input_tokens = CASE WHEN ?12 THEN input_tokens ELSE ?6 END,
                output_tokens = CASE WHEN ?12 THEN output_tokens ELSE ?7 END,
                proposed = ?8, applied = ?9, dropped_json = ?10,
                batches_json = CASE WHEN ?12 THEN batches_json ELSE ?11 END
          WHERE id = ?1",
        params![
            id,
            now,
            end.outcome,
            end.failure_class,
            end.recorded_error().as_deref(),
            end.input_tokens as i64,
            end.output_tokens as i64,
            end.proposed as i64,
            end.applied as i64,
            (!end.dropped.is_empty()).then(|| {
                serde_json::to_string(&end.dropped).expect("dropped entries contain only strings")
            }),
            (!end.batches.is_empty()).then(|| Value::from(end.batches.clone()).to_string()),
            end.panicked,
        ],
    )
    .map(drop)
}

/// Close every run a stopped process left open, keeping its applied work.
pub fn close_interrupted(conn: &Connection, now: i64) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE dream_task_runs SET ended_at = ?1, outcome = 'interrupted' WHERE ended_at IS NULL
           AND CASE WHEN json_valid(batches_json)
                    THEN json_extract(batches_json, '$[0].scheduled_run.own_app') IS NULL ELSE 1 END",
        [now],
    )
}

/// The newest run in the journal that held `role`'s lease, and the generation
/// it held, which is the highest of all: [`journal_leases`] lets no run record
/// a lower one than it found, and no run record a role a later run already
/// holds. So the runs before it need not be read. `None` when none held one.
pub fn newest_lease(conn: &Connection, role: &str) -> rusqlite::Result<Option<(i64, i64)>> {
    conn.query_row(
        "SELECT id, (SELECT value FROM json_each(leases_json) WHERE key = ?1) AS gen
           FROM dream_task_runs WHERE leases_json IS NOT NULL AND gen IS NOT NULL
          ORDER BY id DESC LIMIT 1",
        [role],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
}

/// Record in run `run`'s row that its next batch is sent under `gens`, the
/// generation of each role lease it holds, unless the journal has seen a
/// newer generation of one of them: `Ok(Err)` then says which, and nothing
/// is recorded. A computer that lost a role to another and got it back
/// holds a newer generation, so an older one means a lease this run should
/// no longer act under. The check and the record share one transaction, so
/// two processes can't both pass it with different generations.
///
/// A role that a later run already recorded is refused too. A role belongs to
/// one owner, and a run gets its row after it took that owner's lock, so the
/// later run took the lock from this one, whose lock had lapsed while it
/// stood still. This run could write nothing any more ([`renew_all`]), and
/// its record would put the highest generation behind the newest one
/// ([`newest_lease`]).
pub fn journal_leases(
    conn: &mut Connection,
    run: i64,
    gens: &[(String, i64)],
) -> rusqlite::Result<Result<(), String>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // This relies on Entorhinal keeping each role's generation rising on
    // every computer: it stores a high-water mark that survives restarts,
    // grants a local lease at the mark plus one, and takes a hub lease above
    // both the hub's generation and the mark, so a lease held legitimately
    // never falls below one this journal has seen.
    for (role, gen) in gens {
        let Some((newest, highest)) = newest_lease(&tx, role)? else {
            continue;
        };
        if *gen < highest {
            return Ok(Err(format!(
                "the journal has seen generation {highest} of {role}, newer than this run's {gen}"
            )));
        }
        if newest > run {
            return Ok(Err(format!("a later run already acts for {role}")));
        }
    }
    let held: serde_json::Map<String, Value> = gens
        .iter()
        .map(|(role, gen)| (role.clone(), Value::from(*gen)))
        .collect();
    tx.execute(
        "UPDATE dream_task_runs SET leases_json = ?2 WHERE id = ?1",
        params![run, Value::Object(held).to_string()],
    )?;
    tx.commit()?;
    Ok(Ok(()))
}

/// What an owner's row records for a task that runs once per project and
/// workspace instead of on a schedule ([`super::task::Task::once`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OnceRecord {
    /// The workspace a run of the task completed for, if one did.
    pub done_for: Option<String>,
    /// When the last run ended, and how.
    pub last_run_at: Option<i64>,
    pub last_status: Option<String>,
    /// The runs since the last completed one that did not complete.
    pub failures: i64,
}

/// Whether a run of `kind` for `owner` has ended without failing: applied,
/// found nothing to do, stopped at its budget, handed its role back to
/// another computer, or skipped.
pub fn has_run(conn: &Connection, owner: &OwnerKey, kind: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM dream_task_runs
                         WHERE level = ?1 AND owner_id = ?2 AND kind = ?3
                           AND outcome IN ('applied', 'nothing_to_do', 'budget_stopped', 'handed_back', 'skipped'))",
        rusqlite::params![owner.level, owner.owner_id, kind],
        |row| row.get(0),
    )
}

/// The record of once-per-workspace `task` for `owner`; the default when
/// it never ran.
pub fn once_record(
    conn: &Connection,
    owner: &OwnerKey,
    task: &str,
) -> rusqlite::Result<OnceRecord> {
    // Its last run's end and status, its failures, and its watermark.
    type Stored = (Option<i64>, Option<String>, i64, Option<String>);
    let row: Option<Stored> = conn
        .query_row(
            "SELECT last_run_at, last_status, failures, watermark_json FROM dream_schedules
              WHERE level = ?1 AND owner_id = ?2 AND task = ?3",
            params![owner.level, owner.owner_id, task],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((last_run_at, last_status, failures, watermark)) = row else {
        return Ok(OnceRecord::default());
    };
    let done_for = watermark
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value["workspace"].as_str().map(str::to_owned));
    Ok(OnceRecord {
        done_for,
        last_run_at,
        last_status,
        failures,
    })
}

/// Record how a run of once-per-workspace `task` for `owner` in `workspace`
/// ended. A run that applied its batches or found nothing to do completes
/// the task for that workspace, and its row names the workspace and the run;
/// any other end counts one more failure and leaves the task to be tried
/// again. The row has no schedule and no due time, so the scheduled rounds
/// ([`due`]) never start it.
#[allow(clippy::too_many_arguments)]
pub fn settle_once(
    conn: &Connection,
    owner: &OwnerKey,
    task: &str,
    workspace: &str,
    run: Option<i64>,
    end: &RunEnd,
    now: i64,
) -> rusqlite::Result<()> {
    let done = matches!(end.outcome.as_str(), "applied" | "nothing_to_do");
    let watermark =
        done.then(|| serde_json::json!({"workspace": workspace, "run": run}).to_string());
    conn.execute(
        "INSERT INTO dream_schedules(level, owner_id, task, schedule, next_due_at, last_run_at,
                                     last_status, last_error, failures, watermark_json)
         VALUES (?1, ?2, ?3, '', NULL, ?4, ?5, ?6, CASE WHEN ?7 THEN 0 ELSE 1 END, ?8)
         ON CONFLICT(level, owner_id, task) DO UPDATE
            SET schedule = '', next_due_at = NULL, last_run_at = excluded.last_run_at,
                last_status = excluded.last_status, last_error = excluded.last_error,
                failures = CASE WHEN ?7 THEN 0 ELSE dream_schedules.failures + 1 END,
                watermark_json = COALESCE(excluded.watermark_json, dream_schedules.watermark_json)",
        params![
            owner.level,
            owner.owner_id,
            task,
            now,
            end.outcome,
            end.recorded_error().as_deref(),
            done,
            watermark
        ],
    )
    .map(drop)
}

/// A once-per-workspace run's record must agree with the outcome used to
/// decide whether it will be tried again.
pub fn finish_once(
    conn: &mut Connection,
    owner: &OwnerKey,
    task: &str,
    workspace: &str,
    run: i64,
    end: &RunEnd,
    now: i64,
) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    finish_run(&tx, run, end, now)?;
    settle_once(&tx, owner, task, workspace, Some(run), end, now)?;
    if completed_model_work(end) {
        mc_db::spend_restrictions::Key::nightly(&owner.level, &owner.owner_id, task)
            .remove_from(&tx)?;
    }
    tx.commit()
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
