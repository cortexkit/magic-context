//! Durable state shared by the worker and the installer's polling requests.

use std::path::Path;

use cortexkit_role_compaction::wire::Refusal;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Row, TransactionBehavior};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use super::source::Observed;
use super::wire::{AccountRow, App, Left, Problem, Progress, Status};

pub(super) fn read(path: &Path) -> rusqlite::Result<Connection> {
    let conn = crate::sqlite_checkpoint::open_context(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(std::time::Duration::from_millis(100))?;
    Ok(conn)
}

pub(super) fn write(path: &Path) -> rusqlite::Result<Connection> {
    writer(path, std::time::Duration::from_millis(100))
}

pub(super) fn work_writer(path: &Path) -> rusqlite::Result<Connection> {
    writer(path, std::time::Duration::from_secs(10))
}

fn writer(path: &Path, timeout: std::time::Duration) -> rusqlite::Result<Connection> {
    let conn = crate::sqlite_checkpoint::open_context(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.busy_timeout(timeout)?;
    Ok(conn)
}

pub(super) fn now() -> i64 {
    crate::memory_writes::now_ms()
}

#[derive(Default, Deserialize, Serialize)]
pub(super) struct Totals {
    pub listed: bool,
    #[serde(default)]
    pub created: std::collections::BTreeSet<String>,
    #[serde(default)]
    pub creation_unknown: std::collections::BTreeSet<String>,
    #[serde(default)]
    pub removal_checked: std::collections::BTreeSet<String>,
    pub checked_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub went_back_at_ms: Option<i64>,
    #[serde(default)]
    pub clean_look: bool,
    #[serde(default)]
    pub accounted: bool,
    pub account: Vec<AccountRow>,
    pub left: Vec<Left>,
}

impl Totals {
    pub fn switch_checked_at(&self) -> Option<i64> {
        // An older receipt timestamped the initial copy as well as a recheck.
        self.checked_at_ms.filter(|_| self.clean_look)
    }

    pub fn has_accounted(&self) -> bool {
        self.accounted || !self.account.is_empty()
    }
}

pub(super) struct Move {
    pub id: String,
    state: String,
    pub step: String,
    pub apps: Vec<App>,
    pub after_switch: bool,
    pub old: Observed,
    pub totals: Totals,
    pub problem: Option<Problem>,
    pub started: i64,
}

impl Move {
    pub fn state(&self) -> &str {
        // The schema still accepts only the original terminal states.
        if self.state == "switched" && self.totals.went_back_at_ms.is_some() {
            "went_back"
        } else {
            &self.state
        }
    }
}

pub(super) fn load(conn: &Connection, id: &str) -> rusqlite::Result<Option<Move>> {
    conn.query_row(
        "SELECT move_id,state,step,apps,after_switch,old_store,totals,problem,created_at_ms
           FROM app_moves WHERE move_id = ?1",
        [id],
        |r| {
            Ok(Move {
                id: r.get(0)?,
                state: r.get(1)?,
                step: r.get(2)?,
                apps: json_column(r, 3)?,
                after_switch: r.get(4)?,
                old: json_column(r, 5)?,
                totals: json_optional(r, 6)?.unwrap_or_default(),
                problem: json_optional(r, 7)?,
                started: r.get(8)?,
            })
        },
    )
    .optional()
}

pub(super) fn json_column<T: DeserializeOwned>(row: &Row<'_>, i: usize) -> rusqlite::Result<T> {
    decode(i, row.get_ref(i)?.as_str()?)
}

pub(super) fn json_optional<T: DeserializeOwned>(
    row: &Row<'_>,
    i: usize,
) -> rusqlite::Result<Option<T>> {
    row.get::<_, Option<String>>(i)?
        .as_deref()
        .map(|text| decode(i, text))
        .transpose()
}

fn decode<T: DeserializeOwned>(i: usize, text: &str) -> rusqlite::Result<T> {
    serde_json::from_str(text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(i, rusqlite::types::Type::Text, Box::new(error))
    })
}

pub(super) fn encode<T: Serialize>(value: &T) -> rusqlite::Result<String> {
    serde_json::to_string(value)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

pub(super) fn open_id(conn: &Connection) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT move_id FROM app_moves WHERE state IN ('running','ready','failed')",
        [],
        |r| r.get(0),
    )
    .optional()
}

pub(super) fn require(conn: &Connection, id: &str) -> Result<Move, Refusal> {
    load(conn, id)
        .map_err(super::database)?
        .ok_or_else(|| Refusal::new("unknown_move", "This move doesn't exist.", None))
}

pub(super) fn status(conn: &Connection, id: &str) -> Result<Status, Refusal> {
    let record = require(conn, id)?;
    let state = record.state().to_owned();
    let (projects, chats, messages) = if record.totals.listed {
        conn.query_row(
            "SELECT count(*) FILTER (WHERE kind='project' AND state IN ('done','left')),
                    count(*) FILTER (WHERE kind='project'),
                    count(*) FILTER (WHERE kind='chat' AND json_extract(counts,'$.eligible') AND state IN ('done','left')),
                    count(*) FILTER (WHERE kind='chat' AND json_extract(counts,'$.eligible')),
                    coalesce(sum(json_extract(counts,'$.messages')) FILTER (WHERE kind='chat' AND json_extract(counts,'$.eligible') AND state IN ('done','left')), 0),
                    coalesce(sum(json_extract(counts,'$.messages')) FILTER (WHERE kind='chat' AND json_extract(counts,'$.eligible')), 0),
                    count(*) FILTER (WHERE kind='chat' AND state='left' AND reason='cannot_read')
               FROM app_move_units WHERE move_id=?1",
            [id],
            |row| Ok((
                Some(Progress { done: row.get::<_, i64>(0)? as u64, total: row.get::<_, i64>(1)? as u64, left: 0 }),
                Some(Progress { done: row.get::<_, i64>(2)? as u64, total: row.get::<_, i64>(3)? as u64, left: row.get::<_, i64>(6)? as u64 }),
                Some(Progress { done: row.get::<_, i64>(4)? as u64, total: row.get::<_, i64>(5)? as u64, left: 0 }),
            )),
        ).map_err(super::database)?
    } else {
        (None, None, None)
    };
    Ok(Status {
        move_id: record.id,
        apps: record.apps,
        old_store: record.old.public(),
        started_at_ms: record.started,
        step: matches!(state.as_str(), "running" | "failed").then_some(record.step),
        state,
        checked_at_ms: record.totals.switch_checked_at(),
        went_back_at_ms: record.totals.went_back_at_ms,
        projects,
        chats,
        messages,
        account: record.totals.account,
        left: record.totals.left,
        problem: record.problem,
    })
}

/// Do not let a worker leaving a step overwrite a concurrent request to give up.
pub(super) fn step(path: &Path, id: &str, from: &str, to: &str) -> rusqlite::Result<bool> {
    Ok(work_writer(path)?.execute(
        "UPDATE app_moves SET step=?3,updated_at_ms=?4 WHERE move_id=?1 AND state='running' AND step=?2",
        params![id, from, to, now()],
    )? == 1)
}

pub(super) fn finish(
    path: &Path,
    id: &str,
    step: &str,
    terminal: &str,
    totals: &Totals,
    problem: Option<Problem>,
) -> rusqlite::Result<()> {
    work_writer(path)?.execute(
        "UPDATE app_moves SET state=?3,totals=?4,problem=?5,updated_at_ms=?6
         WHERE move_id=?1 AND state='running' AND step=?2",
        params![
            id,
            step,
            terminal,
            encode(totals)?,
            problem.as_ref().map(encode).transpose()?,
            now()
        ],
    )?;
    Ok(())
}

pub(super) fn fail(path: &Path, id: &str, step: &str, problem: Problem) -> rusqlite::Result<()> {
    work_writer(path)?.execute(
        "UPDATE app_moves SET state='failed',problem=?3,updated_at_ms=?4
         WHERE move_id=?1 AND state='running' AND step=?2",
        params![id, step, encode(&problem)?, now()],
    )?;
    Ok(())
}

pub(super) fn update_source(
    path: &Path,
    id: &str,
    old: &Observed,
    from: &str,
) -> rusqlite::Result<()> {
    let mut conn = work_writer(path)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "UPDATE app_moves SET step='listing',old_store=?3,updated_at_ms=?4,
            totals=json_set(totals,'$.clean_look',json('false'))
         WHERE move_id=?1 AND state='running' AND step=?2",
        params![id, from, encode(old)?, now()],
    )?;
    tx.commit()
}
