//! Recovery for a cron run whose task can plan again from committed work.

use std::borrow::Cow;

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{cron, store, tasks};
use store::{Due, OwnerKey, Predecessor};

pub(super) const DELAY_MS: i64 = 120_000;
const LOCK_GRACE_MS: i64 = 5_000;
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
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pid_namespace: Option<String>,
    /// When startup made this exact slot due again. A schedule edit or
    /// settlement must not pick up a previous occurrence's budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resume_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    disposition: Option<Disposition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    own_app: Option<AppDispatch>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum AppDispatch {
    Unsent,
    MayHaveSent,
}

enum JournalStart {
    Managed(Option<i64>),
    OwnApp,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Disposition {
    RetryScheduled,
    LimitReached,
    HolderAlive,
    HolderNotProvenGone,
    SlotChanged,
    NotResumable,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    Gone,
    Alive,
    Unknown,
}

pub fn start_run(
    conn: &mut Connection,
    due: &Due,
    kind: &str,
    profile: &str,
    now: i64,
    holder: &str,
    pid: u32,
) -> rusqlite::Result<i64> {
    if !eligible(kind) {
        return store::start_run(conn, &due.owner, &due.task, kind, profile, now);
    }
    // The owner lock is already held. Use one transaction so the predecessor
    // and the new row describe the same schedule snapshot.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let id = start_run_in(&tx, due, kind, profile, now, (holder, pid))?;
    tx.commit()?;
    Ok(id)
}

pub(super) fn start_run_in(
    conn: &Connection,
    due: &Due,
    kind: &str,
    profile: &str,
    now: i64,
    writer: (&str, u32),
) -> rusqlite::Result<i64> {
    if !eligible(kind) {
        return store::start_run(conn, &due.owner, &due.task, kind, profile, now);
    }
    let predecessor = store::resume_predecessor(conn, due, None, true)?.map(Predecessor::id);
    insert_journaled(
        conn,
        due,
        kind,
        profile,
        now,
        writer,
        JournalStart::Managed(predecessor),
    )
}

pub(super) fn pending_retry(
    conn: &Connection,
    due: &Due,
    kind: &str,
) -> rusqlite::Result<Option<i64>> {
    if !eligible(kind) {
        return Ok(None);
    }
    Ok(match store::resume_predecessor(conn, due, None, true)? {
        Some(Predecessor::Interrupted(id)) => Some(id),
        _ => None,
    })
}

/// A manual start only journals a pending restart retry. Check again under
/// the owner lock and in the insert transaction so the preview cannot
/// promise a continuation and instead start an unrelated run.
pub(super) fn start_manual(
    conn: &mut Connection,
    due: &Due,
    kind: &str,
    profile: &str,
    now: i64,
    writer: (&str, u32),
    retry: Option<i64>,
) -> rusqlite::Result<Option<i64>> {
    if !eligible(kind) {
        return store::start_run(conn, &due.owner, &due.task, kind, profile, now).map(Some);
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current = store::schedule_of(&tx, &due.owner, &due.task)?;
    let pending = current
        .as_ref()
        .map(|slot| pending_retry(&tx, slot, kind))
        .transpose()?
        .flatten();
    if pending != retry {
        return Ok(None);
    }
    let id = match retry {
        Some(prior) => insert_journaled(
            &tx,
            due,
            kind,
            profile,
            now,
            writer,
            JournalStart::Managed(Some(prior)),
        )?,
        None => store::start_run(&tx, &due.owner, &due.task, kind, profile, now)?,
    };
    tx.commit()?;
    Ok(Some(id))
}

pub(super) fn start_own_app(
    conn: &Connection,
    due: &Due,
    kind: &str,
    profile: &str,
    now: i64,
    writer: (&str, u32),
) -> rusqlite::Result<Option<i64>> {
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    // A slot that was settled while this run waited must not ask again. A
    // task held for its app has no due time; a person can still start it.
    let settled = due.next_due_at != 0 && !store::same_slot(&tx, due)?;
    if !reconcile_own_app(&tx, due, now)? || settled {
        tx.commit()?;
        return Ok(None);
    }
    let id = insert_journaled(&tx, due, kind, profile, now, writer, JournalStart::OwnApp)?;
    tx.commit()?;
    Ok(Some(id))
}

/// Used after taking the owner's lock. Do not start a slot that the previous
/// holder may have asked in the person's app, even over the managed client.
pub(super) fn reconcile_own_app(conn: &Connection, due: &Due, now: i64) -> rusqlite::Result<bool> {
    let open = conn
        .query_row(
            "SELECT id, batches_json FROM dream_task_runs
           WHERE level = ?1 AND owner_id = ?2 AND task = ?3 AND ended_at IS NULL
             AND json_valid(batches_json)
             AND json_extract(batches_json, '$[0].scheduled_run.own_app') IS NOT NULL
           ORDER BY id DESC LIMIT 1",
            params![due.owner.level, due.owner.owner_id, due.task],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    if let Some((id, batches)) = open {
        let Some(run) = header(Some(&batches)) else {
            return Ok(false);
        };
        let Some(dispatch) = run.own_app else {
            return Ok(false);
        };
        // The caller has the owner lock. An older holder whose expiry kept
        // startup from settling this run no longer owns the right to send.
        recover_own_app(
            conn,
            id,
            &due.owner,
            &due.task,
            &run,
            dispatch,
            Liveness::Gone,
            now,
        )?;
        return Ok(dispatch == AppDispatch::Unsent);
    }
    Ok(true)
}

/// A lost answer must not become another paid question. Record that dispatch
/// may happen before calling the app; only a run still marked unsent can retry.
pub(super) fn before_own_app_question(
    conn: &Connection,
    run: i64,
    holder: &str,
) -> rusqlite::Result<bool> {
    conn.execute(
        "UPDATE dream_task_runs SET batches_json = json_set(batches_json, '$[0].scheduled_run.own_app', 'may_have_sent')
           WHERE id = ?1 AND ended_at IS NULL AND json_extract(batches_json, '$[0].scheduled_run.holder') = ?2
             AND json_extract(batches_json, '$[0].scheduled_run.own_app') IS NOT NULL",
        params![run, holder],
    ).map(|changed| changed == 1)
}

fn insert_journaled(
    conn: &Connection,
    due: &Due,
    kind: &str,
    profile: &str,
    now: i64,
    (holder, pid): (&str, u32),
    start: JournalStart,
) -> rusqlite::Result<i64> {
    let (predecessor, own_app) = match start {
        JournalStart::Managed(predecessor) => (predecessor, None),
        JournalStart::OwnApp => (None, Some(AppDispatch::Unsent)),
    };
    let batches = serde_json::to_string(&[Header {
        scheduled_run: ScheduledRun {
            schedule: due.schedule.clone(),
            due_at: due.next_due_at,
            predecessor,
            holder: holder.to_owned(),
            pid: Some(pid),
            pid_namespace: pid_namespace(),
            resume_at: None,
            disposition: None,
            own_app,
        },
    }])
    .expect("a scheduled run header contains only strings and integers");
    conn.execute(
        "INSERT INTO dream_task_runs(task, kind, level, owner_id, profile, started_at, batches_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![due.task, kind, due.owner.level, due.owner.owner_id, profile, now, batches],
    )?;
    Ok(conn.last_insert_rowid())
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

/// `None` for a run that did not open a cron journal.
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

/// A surviving writer still plans for the same occurrence when recovery has
/// only delayed the retry. A settings edit or a different slot is not a retry.
pub(super) fn same_redirected_slot(
    conn: &Connection,
    due: &Due,
    run: i64,
) -> rusqlite::Result<bool> {
    let batches: Option<String> = conn
        .query_row(
            "SELECT batches_json FROM dream_task_runs WHERE id = ?1 AND outcome = 'interrupted'",
            [run],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    if let Some(at) = header(batches.as_deref()).and_then(|journal| {
        (journal.disposition == Some(Disposition::HolderNotProvenGone)
            && journal.schedule == due.schedule)
            .then_some(journal.resume_at)
            .flatten()
    }) {
        return store::same_slot(
            conn,
            &Due {
                next_due_at: at,
                ..due.clone()
            },
        );
    }
    Ok(false)
}

/// A writer that survived recovery may settle its delayed retry only while
/// it still holds the exact lock and nobody has moved that retry's slot.
pub(super) fn finish_claim<'a>(
    conn: &Connection,
    due: &'a Due,
    run: i64,
    holder: &str,
    now: i64,
) -> rusqlite::Result<Option<Cow<'a, Due>>> {
    let interrupted: Option<Option<String>> = conn
        .query_row(
            "SELECT batches_json FROM dream_task_runs WHERE id = ?1 AND outcome = 'interrupted'",
            [run],
            |row| row.get(0),
        )
        .optional()?;
    let Some(journal) = header(interrupted.as_ref().and_then(|batches| batches.as_deref())) else {
        return Ok(Some(Cow::Borrowed(due)));
    };
    // A visible live writer kept its original due time and finishes normally.
    let Some(disposition) = journal.disposition else {
        return Ok(Some(Cow::Borrowed(due)));
    };
    if disposition == Disposition::HolderAlive {
        return Ok(Some(Cow::Borrowed(due)));
    }
    let Some(resume_at) = journal
        .resume_at
        .filter(|_| disposition == Disposition::HolderNotProvenGone)
    else {
        return Ok(None);
    };
    if journal.schedule != due.schedule || journal.due_at != due.next_due_at {
        return Ok(None);
    }
    let held = store::lock_holder(conn, &due.owner, now)?;
    if journal.holder != holder
        || !held.is_some_and(|(writer, task)| writer == holder && task == due.task)
    {
        return Ok(None);
    }
    let redirected = Due {
        next_due_at: resume_at,
        ..due.clone()
    };
    Ok(store::same_slot(conn, &redirected)?.then_some(Cow::Owned(redirected)))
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
    first_claimed_at: Option<i64>,
}

/// Follow only links to earlier runs of the same owner and task. Waits
/// contribute usage but don't count toward the interruption limit.
pub(super) fn history(
    conn: &Connection,
    owner: &OwnerKey,
    task: &str,
    prior: i64,
) -> rusqlite::Result<History> {
    // A docs run records each folder's end after the folder's wait, so the
    // link to its predecessor is not always in the last entry.
    let resumed = |batches: &str| {
        format!(
            "(SELECT json_extract({batches}, entry.fullkey || '.resumed_run')
                FROM json_each({batches}) entry
               WHERE json_extract({batches}, entry.fullkey || '.resumed_run') IS NOT NULL
               ORDER BY entry.key DESC LIMIT 1)"
        )
    };
    conn.query_row(
        &format!(
            "WITH RECURSIVE lineage(id, outcome, spent, predecessor, due_at) AS (
            SELECT id, outcome, input_tokens + output_tokens,
                    CASE WHEN outcome IN ('waiting', 'pack_changed') THEN {first}
                       ELSE json_extract(batches_json, '$[0].scheduled_run.predecessor') END,
                   json_extract(batches_json, '$[0].scheduled_run.due_at')
              FROM dream_task_runs WHERE id = ?1 AND level = ?2 AND owner_id = ?3 AND task = ?4
                AND outcome IN ('waiting', 'interrupted', 'pack_changed')
            UNION ALL
            SELECT r.id, r.outcome, r.input_tokens + r.output_tokens,
                    CASE WHEN r.outcome IN ('waiting', 'pack_changed') THEN {next}
                        ELSE json_extract(r.batches_json, '$[0].scheduled_run.predecessor') END,
                   json_extract(r.batches_json, '$[0].scheduled_run.due_at')
              FROM lineage l JOIN dream_task_runs r ON r.id = l.predecessor
             WHERE r.id < l.id AND r.level = ?2 AND r.owner_id = ?3 AND r.task = ?4
                AND r.outcome IN ('waiting', 'interrupted', 'pack_changed')
         ) SELECT COALESCE(SUM(spent), 0), COUNT(CASE WHEN outcome = 'interrupted' THEN 1 END),
                   COALESCE(MAX(CASE WHEN id = ?1 THEN outcome = 'waiting' END), 0),
                   (SELECT due_at FROM lineage WHERE due_at IS NOT NULL ORDER BY id LIMIT 1)
              FROM lineage",
            first = resumed("batches_json"),
            next = resumed("r.batches_json"),
        ),
        params![prior, owner.level, owner.owner_id, task],
        |row| {
            Ok(History {
                tokens: mc_base::storage_values::read_unsigned(row, 0)?,
                interruptions: row.get(1)?,
                last_waited: row.get(2)?,
                first_claimed_at: row.get(3)?,
            })
        },
    )
}

pub struct Recovery {
    pub closed: usize,
    pub(super) retries: Vec<Retry>,
    pub limited: Vec<String>,
    pub alive: Vec<String>,
}

pub(super) struct Retry {
    pub kind: String,
    pub number: i64,
}

/// A stopped process's run and any change to its schedule are recorded
/// together. A second startup before dispatch won't move the retry later.
pub fn recover(
    conn: &mut Connection,
    now: i64,
    namespace: Option<&str>,
    probe: impl Fn(u32) -> Liveness,
) -> rusqlite::Result<Recovery> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let candidates = {
        let mut stmt = tx.prepare(
            "SELECT id, kind, level, owner_id, task, batches_json, ended_at IS NOT NULL, EXISTS (
                SELECT 1 FROM dream_task_runs newer WHERE newer.id > r.id
                 AND newer.level = r.level AND newer.owner_id = r.owner_id AND newer.task = r.task
               ) FROM dream_task_runs r
              WHERE batches_json IS NOT NULL AND (ended_at IS NULL OR (
                outcome = 'interrupted' AND CASE WHEN json_valid(batches_json) THEN
                  json_type(batches_json, '$[0].scheduled_run') = 'object'
                  AND json_extract(batches_json, '$[0].scheduled_run.disposition') IS NULL
                  AND json_extract(batches_json, '$[0].scheduled_run.resume_at') IS NULL END
              ))",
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
                row.get::<_, bool>(6)?,
                row.get::<_, bool>(7)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut retries = Vec::new();
    let mut limited = Vec::new();
    let mut alive = Vec::new();
    let mut closed_app_runs = 0;
    for (id, kind, owner, task, batches, closed, superseded) in candidates {
        let Some(run) = header(Some(&batches)) else {
            continue;
        };
        let writer = match (namespace, run.pid_namespace.as_deref(), run.pid) {
            (Some(here), Some(there), Some(pid)) if here == there => probe(pid),
            _ => Liveness::Unknown,
        };
        if let Some(dispatch) = run.own_app {
            closed_app_runs +=
                recover_own_app(&tx, id, &owner, &task, &run, dispatch, writer, now)?;
            continue;
        }
        // A send may have reached the runner after an earlier release saw it
        // as absent. Ask again for the interrupted run's attributed children
        // and leave a new run to the next regular schedule, not a resume.
        let name = store::runner_name(&tx, &id.to_string())?;
        let deleted = (closed || writer != Liveness::Alive)
            && mc_db::side_chats::nightly_input_deleted(&tx, &name, now)?;
        if deleted {
            let next = cron::next_due(&run.schedule, now.max(run.due_at));
            tx.execute(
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
            mark(&tx, id, Disposition::NotResumable, None)?;
            continue;
        }
        if !eligible(&kind) || superseded {
            if !closed {
                let disposition = if superseded {
                    Disposition::SlotChanged
                } else {
                    Disposition::NotResumable
                };
                mark(&tx, id, disposition, None)?;
            }
            continue;
        }
        if !closed && writer == Liveness::Alive {
            // A visible writer can still finish and settle the slot it took.
            if store::schedule_of(&tx, &owner, &task)?.is_some_and(|due| {
                !due.schedule.is_empty()
                    && due.schedule == run.schedule
                    && due.next_due_at == run.due_at
            }) {
                mark(&tx, id, Disposition::HolderAlive, None)?;
                alive.push(kind);
            } else {
                mark(&tx, id, Disposition::SlotChanged, None)?;
            }
            continue;
        }
        let past = run
            .predecessor
            .map(|prior| history(&tx, &owner, &task, prior))
            .transpose()?;
        let interruptions = past.as_ref().map_or(0, |history| history.interruptions);
        let retry = interruptions < MAX_RESUMES;
        let next = if retry {
            // An older build closed this row but did not change its due time.
            let earliest = if closed {
                run.due_at
            } else {
                now.saturating_add(DELAY_MS)
            };
            // A PID that is still in use cannot change an older build's
            // completed close. Only the exact lock can delay that retry.
            let lock_end = if writer == Liveness::Unknown || (closed && writer == Liveness::Alive) {
                tx.query_row(
                    "SELECT expires_at FROM dream_locks WHERE level = ?1 AND owner_id = ?2
                      AND task = ?3 AND holder = ?4 AND expires_at > ?5",
                    params![owner.level, owner.owner_id, task, run.holder, now],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
            } else {
                None
            };
            Some(lock_end.map_or(earliest, |end| {
                earliest.max(end.saturating_add(LOCK_GRACE_MS))
            }))
        } else {
            let occurrence = past
                .and_then(|history| history.first_claimed_at)
                .unwrap_or(run.due_at);
            cron::next_due(&run.schedule, now.max(occurrence))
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
            if !closed {
                mark(&tx, id, Disposition::SlotChanged, None)?;
            }
            continue;
        }
        if writer == Liveness::Gone {
            tx.execute(
                "DELETE FROM dream_locks WHERE level = ?1 AND owner_id = ?2 AND task = ?3 AND holder = ?4",
                params![owner.level, owner.owner_id, task, run.holder],
            )?;
        }
        if retry {
            let disposition = if writer == Liveness::Gone {
                Disposition::RetryScheduled
            } else {
                Disposition::HolderNotProvenGone
            };
            mark(&tx, id, disposition, next)?;
            retries.push(Retry {
                kind,
                number: interruptions + 1,
            });
        } else {
            mark(&tx, id, Disposition::LimitReached, None)?;
            limited.push(kind);
        }
    }
    if let Some(here) = namespace {
        release_gone_holders(&tx, here, &probe)?;
    }
    let closed = closed_app_runs + store::close_interrupted(&tx, now)?;
    tx.commit()?;
    Ok(Recovery {
        closed,
        retries,
        limited,
        alive,
    })
}

#[allow(clippy::too_many_arguments)]
fn recover_own_app(
    conn: &Connection,
    id: i64,
    owner: &OwnerKey,
    task: &str,
    run: &ScheduledRun,
    dispatch: AppDispatch,
    writer: Liveness,
    now: i64,
) -> rusqlite::Result<usize> {
    if writer == Liveness::Alive
        || (writer == Liveness::Unknown
            && store::lock_holder(conn, owner, now)?
                .is_some_and(|(holder, _)| holder == run.holder))
    {
        return Ok(0);
    }
    let closed = conn.execute(
        "UPDATE dream_task_runs SET ended_at = ?2, outcome = 'interrupted', error = ?3
           WHERE id = ?1 AND ended_at IS NULL",
        params![
            id,
            now,
            "Magic Context restarted before this app task finished."
        ],
    )?;
    if closed == 0 {
        return Ok(0);
    }
    if dispatch == AppDispatch::MayHaveSent {
        // A manual run might have started before its regular slot. Preserve
        // that future slot rather than skipping it as well.
        let next = if run.due_at > now {
            Some(run.due_at)
        } else {
            cron::next_due(&run.schedule, now)
        };
        conn.execute(
            "UPDATE dream_schedules SET next_due_at = ?6
               WHERE level = ?1 AND owner_id = ?2 AND task = ?3 AND schedule != ''
                 AND schedule = ?4 AND coalesce(next_due_at, 0) = ?5",
            params![
                owner.level,
                owner.owner_id,
                task,
                run.schedule,
                run.due_at,
                next
            ],
        )?;
    }
    mark(conn, id, Disposition::NotResumable, None)?;
    Ok(closed)
}

/// How a process names itself in the locks it holds: its pid, a nonce that
/// tells it from another process with the same pid, and the namespace the
/// pid is counted in, so a later process can tell whether it still runs.
pub(super) fn holder_name(pid: u32, nonce: u64) -> String {
    let namespace = pid_namespace().unwrap_or_default();
    format!("ck-mc:{pid}:{nonce:016x}:{namespace}")
}

/// The pid and namespace in a [`holder_name`]. `None` for a holder that names
/// no namespace, as older builds wrote them: its pid could belong to a
/// process this one can't see.
fn holder_process(holder: &str) -> Option<(u32, &str)> {
    let mut parts = holder.strip_prefix("ck-mc:")?.splitn(3, ':');
    let pid = parts.next()?.parse().ok()?;
    let namespace = parts.nth(1).filter(|namespace| !namespace.is_empty())?;
    Some((pid, namespace))
}

/// Delete every lock whose holder is provably gone, whichever task it was
/// taken for. A lock keeps every task of its owner from running, so one a
/// dead process left behind must not outlive it, even when the interrupted
/// task itself has no journal to resume from.
fn release_gone_holders(
    conn: &Connection,
    here: &str,
    probe: &impl Fn(u32) -> Liveness,
) -> rusqlite::Result<()> {
    let holders: Vec<String> = conn
        .prepare("SELECT DISTINCT holder FROM dream_locks")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for holder in holders {
        if holder_process(&holder)
            .is_some_and(|(pid, there)| there == here && probe(pid) == Liveness::Gone)
        {
            conn.execute("DELETE FROM dream_locks WHERE holder = ?1", [&holder])?;
        }
    }
    Ok(())
}

fn mark(
    conn: &Connection,
    run: i64,
    disposition: Disposition,
    resume_at: Option<i64>,
) -> rusqlite::Result<()> {
    let name = serde_json::to_value(disposition).expect("a disposition is a closed word");
    conn.execute(
        "UPDATE dream_task_runs SET batches_json = json_set(batches_json,
          '$[0].scheduled_run.disposition', ?2, '$[0].scheduled_run.resume_at', ?3) WHERE id = ?1",
        params![run, name.as_str(), resume_at],
    )
    .map(drop)
}

pub fn pid_namespace() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link("/proc/self/ns/pid")
            .ok()?
            .into_os_string()
            .into_string()
            .ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Some("system".to_owned())
    }
}

pub(super) fn probe_pid(pid: u32) -> Liveness {
    #[cfg(unix)]
    if let Some(pid) = nix::libc::pid_t::try_from(pid).ok().filter(|pid| *pid > 0) {
        // A probe that sends no signal distinguishes a missing process from
        // an inconclusive answer such as permission denied.
        return match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None) {
            Err(nix::errno::Errno::ESRCH) => Liveness::Gone,
            Ok(()) => Liveness::Alive,
            _ => Liveness::Unknown,
        };
    }
    #[cfg(not(unix))]
    let _ = pid;
    Liveness::Unknown
}

#[cfg(test)]
#[path = "restart_tests.rs"]
pub(super) mod tests;
