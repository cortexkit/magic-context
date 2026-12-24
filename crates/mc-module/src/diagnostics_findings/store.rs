use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{params, Connection, Row};

use super::*;

// Account waits can last up to seven days. The index ranges on start time,
// so look back that far before applying the actual end-time window.
const HISTORIAN_START_LOOKBACK_MS: i64 = 7 * 24 * 60 * 60 * 1_000;
const CHAT_LIMIT: usize = 200;
const HISTORIAN_HINT: &str =
    "Look for ‘session: summary failed’ or ‘stretch model did not produce usable text’ in the Magic Context log.";
const NIGHTLY_HINT: &str = "Read dreamer.runs and dreamer.run for the sampled project and run IDs.";
const STORE_HINT: &str = "Run ck doctor to check that mc.db is readable and in WAL mode.";

pub(super) const HISTORIAN_SQL: &str =
    "SELECT id, session_id, harness, task, status, error, ended_at
    FROM subagent_invocations INDEXED BY idx_sai_subagent
    WHERE subagent = 'historian' AND started_at BETWEEN ?1 AND ?2 AND ended_at BETWEEN ?3 AND ?2
    ORDER BY started_at DESC, id DESC";

pub(super) const CHAT_SQL: &str = "SELECT id, session_id, harness, task, status, error, ended_at
    FROM subagent_invocations INDEXED BY idx_sai_session_started
    WHERE session_id = ?1 AND started_at <= ?2 AND harness = ?3 AND task IS ?4
      AND subagent = 'historian' AND ended_at <= ?2
    ORDER BY started_at DESC, id DESC LIMIT 3";

pub(super) const SCHEDULES_SQL: &str =
    "SELECT owner_id, task FROM dream_schedules WHERE level = 'project'";
pub(super) const NIGHTLY_SQL: &str = "SELECT id, ended_at, outcome
    FROM dream_task_runs INDEXED BY idx_dream_task_runs_owner
    WHERE level = 'project' AND owner_id = ?1 AND started_at <= ?2 AND task = ?3 AND ended_at <= ?2
    ORDER BY started_at DESC, id DESC LIMIT 2";

pub(super) fn collect(conn: Option<&Connection>, reply: &mut Reply) {
    let now = reply.generated_at_ms;
    let since = now.saturating_sub(reply.window_ms);
    // Both summary queries must see the same version of the telemetry rows.
    let snapshot = conn.and_then(|conn| conn.unchecked_transaction().ok());
    match snapshot
        .as_ref()
        .and_then(|conn| summary_failures(conn, since, now).ok())
    {
        Some((findings, omitted)) => {
            reply.findings.extend(findings);
            if omitted > 0 {
                reply.coverage.insert(
                    SUMMARY_FAILURES,
                    Coverage {
                        since_ms: since,
                        truncated: true,
                        chats_omitted: Some(omitted),
                    },
                );
            }
        }
        None => reply.unavailable(SUMMARY_FAILURES, STORE_HINT),
    }
    match snapshot
        .as_ref()
        .and_then(|conn| nightly_failures(conn, since, now).ok())
    {
        Some(findings) => reply.findings.extend(findings),
        None => reply.unavailable(NIGHTLY_FAILURES, STORE_HINT),
    }
}

struct Invocation {
    id: i64,
    chat: String,
    harness: String,
    task: Option<String>,
    status: String,
    error: Option<String>,
    ended: i64,
}

impl Invocation {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            chat: row.get(1)?,
            harness: row.get(2)?,
            task: row.get(3)?,
            status: row.get(4)?,
            error: row.get(5)?,
            ended: row.get(6)?,
        })
    }

    fn failure(&self) -> Option<&'static str> {
        if !matches!(self.status.as_str(), "failed" | "timed_out") {
            return None;
        }
        // Legacy invocations may have stored full provider replies in error.
        // Only the listed failure classes are safe to relay.
        Some(match self.error.as_deref() {
            Some("account_wait" | "stopped") => return None,
            Some("never_ran") => "never_ran",
            Some("unconfirmed") => "unconfirmed",
            Some("pack_changed") => "pack_changed",
            Some("provider_error") => "provider_error",
            Some("prompt_over_window") => "prompt_over_window",
            Some("timeout") => "timeout",
            Some("invalid_turn_one_reply") => "invalid_turn_one_reply",
            Some("invalid_stretch_reply") => "invalid_stretch_reply",
            Some("unusable_stretch_forms") => "unusable_stretch_forms",
            Some("output_limit") => "output_limit",
            Some("permanent") => "permanent",
            Some("transient") => "transient",
            Some("send_failed") => "send_failed",
            Some("host_refused") => "host_refused",
            _ if self.status == "timed_out" => "timeout",
            _ => "unattributed",
        })
    }

    fn sample(&self, class: &'static str) -> Value {
        json!({"invocation_id": self.id, "chat_id": bounded_id(&self.chat),
            "harness": bounded_id(&self.harness), "code": class, "at_ms": self.ended})
    }
}

#[derive(Default)]
struct Task {
    total: usize,
    failed: usize,
    classes: BTreeMap<&'static str, FailureClass>,
}

type Chat = (String, String);

#[derive(Default)]
struct FailureClass {
    series: Series,
    affected: BTreeSet<Chat>,
}

#[derive(Default)]
struct FailedChat {
    newest: i64,
    tasks: BTreeSet<Option<String>>,
}

fn summary_failures(
    conn: &Connection,
    since: i64,
    now: i64,
) -> rusqlite::Result<(Vec<Finding>, usize)> {
    let mut tasks: BTreeMap<Option<String>, Task> = BTreeMap::new();
    let mut chats: BTreeMap<Chat, FailedChat> = BTreeMap::new();
    let mut recent = conn.prepare(HISTORIAN_SQL)?;
    let rows = recent.query_map(
        params![
            since.saturating_sub(HISTORIAN_START_LOOKBACK_MS),
            now,
            since
        ],
        Invocation::read,
    )?;
    for row in rows {
        let row = row?;
        let task = tasks.entry(row.task.clone()).or_default();
        task.total += 1;
        if let Some(class) = row.failure() {
            task.failed += 1;
            let FailureClass { series, affected } = task.classes.entry(class).or_default();
            series.add(row.ended, || row.sample(class));
            let chat = (row.harness, row.chat);
            affected.insert(chat.clone());
            let failed = chats.entry(chat).or_insert_with(|| FailedChat {
                newest: row.ended,
                ..FailedChat::default()
            });
            failed.newest = failed.newest.max(row.ended);
            failed.tasks.insert(row.task);
        }
    }

    let mut findings = Vec::new();
    for (name, task) in tasks {
        if task.total < 8 || task.failed < task.total.div_ceil(4) {
            continue;
        }
        let name = task_name(name.as_deref());
        for (class, FailureClass { series, affected }) in task.classes {
            let summary = format!("{} of {} {name} summary runs failed in the window; {} failures ({class}) affected {} chats since {}.",
                task.failed, task.total, series.count, affected.len(), at(series.first));
            findings.push(series.finding(
                SUMMARY_FAILURES,
                key(&[&name, class]),
                Severity::Warn,
                summary,
                HISTORIAN_HINT,
            ));
        }
    }

    let mut chats: Vec<_> = chats.into_iter().collect();
    chats.sort_unstable_by(|a, b| b.1.newest.cmp(&a.1.newest).then_with(|| a.0.cmp(&b.0)));
    let omitted = chats.len().saturating_sub(CHAT_LIMIT);
    let mut newest = conn.prepare(CHAT_SQL)?;
    for ((harness, chat), failed) in chats.into_iter().take(CHAT_LIMIT) {
        for task in failed.tasks {
            let rows = newest.query_map(params![chat, now, harness, task], Invocation::read)?;
            let rows = rows.collect::<rusqlite::Result<Vec<_>>>()?;
            if rows.len() != 3
                || rows[0].ended < since
                || rows.iter().any(|row| row.failure().is_none())
            {
                continue;
            }
            let last_class = rows[0].failure().expect("three failures");
            let task = task_name(task.as_deref());
            let mut series = Series::default();
            for row in rows {
                let class = row.failure().expect("three failures");
                series.add(row.ended, || row.sample(class));
            }
            let summary = format!("3 {task} summaries in a row failed for one chat since {} (latest: {last_class}), so its context no longer shrinks.", at(series.first));
            findings.push(series.finding(
                SUMMARY_FAILURES,
                key(&[&task, &bounded_id(&harness), &bounded_id(&chat)]),
                Severity::Error,
                summary,
                HISTORIAN_HINT,
            ));
        }
    }
    Ok((findings, omitted))
}

fn task_name(task: Option<&str>) -> String {
    bounded_id(task.unwrap_or("unattributed"))
}

fn nightly_failures(conn: &Connection, since: i64, now: i64) -> rusqlite::Result<Vec<Finding>> {
    let mut findings = Vec::new();
    let mut schedules = conn.prepare(SCHEDULES_SQL)?;
    let schedules = schedules.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut recent = conn.prepare(NIGHTLY_SQL)?;
    for schedule in schedules {
        let (project, task) = schedule?;
        let rows = recent.query_map(params![project, now, task], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        let rows = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        let mut series = Series::default();
        for (id, ended, outcome) in &rows {
            let code = match outcome.as_deref() {
                Some("failed") => "failed",
                Some("lock_lost") => "lock_lost",
                Some("lease_lost") => "lease_lost",
                _ => break,
            };
            if series.count == 0 && *ended < since {
                break;
            }
            series.add(*ended, || json!({"project_id": bounded_id(&project), "task": bounded_id(&task), "run_id": id, "code": code, "at_ms": ended}));
        }
        if series.count == 0 {
            continue;
        }
        let name = bounded_id(&task);
        let (severity, message) = if series.count == 1 {
            (Severity::Warn, "The newest run failed")
        } else {
            (Severity::Error, "The last two runs failed")
        };
        let summary = format!(
            "{message} for nightly task {name} in one project since {}.",
            at(series.first)
        );
        findings.push(series.finding(
            NIGHTLY_FAILURES,
            key(&[&bounded_id(&project), &name]),
            severity,
            summary,
            NIGHTLY_HINT,
        ));
    }
    Ok(findings)
}
