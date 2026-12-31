//! Read and answer the keeper's local proposals through `ctx_memory`.

use std::collections::HashSet;

use chrono::NaiveDate;
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};

use super::finalize::{self, Change, Saved, State};
use super::gate::{self, Kind, Row, TextError, Verdict};
use super::lines::Lines;
use super::mirror::WatchedFile;
use super::session::{atomic, display};
use super::siblings::{self, Siblings};
use crate::context_db::ContextDb;
use crate::memory_categories::Categories;
use crate::memory_profile::visibility::Reader;
use crate::summary::two_pass::envelope::end_of_date_ms;

pub const OTHER_COMPUTER: &str = "the keeper for this project runs on another computer";

fn printed_call(action: &str, memory: i64, number: i64) -> Value {
    json!({"action": action, "content": "", "category": "", "ids": [memory, number]})
}

pub fn accept_call(memory: i64, proposal: i64) -> Value {
    printed_call("accept", memory, proposal)
}

pub fn keep_call(memory: i64, proposal: i64) -> Value {
    printed_call("keep", memory, proposal)
}

pub fn restore_call(memory: i64, revision: i64) -> Value {
    printed_call("restore", memory, revision)
}

pub struct Policy<'a> {
    pub today: NaiveDate,
    pub now: i64,
    pub lines: Option<&'a Lines>,
}

#[derive(Clone, Copy)]
pub struct Access<'a> {
    pub reader: &'a Reader,
    pub categories: &'a Categories,
}

#[derive(PartialEq, Eq)]
pub struct Proposal {
    pub number: i64,
    pub memory: i64,
    revision: i64,
    survivor: Option<(i64, i64)>,
    kind: String,
    pub payload: String,
    pub evidence: String,
    watched: String,
}

/// The open proposals of the project `?1`.
const OPEN: &str = "SELECT proposal_id,memory_id,memory_revision,survivor_id,survivor_revision,
            verdict_kind,payload_json,evidence_json,watched_files_json
       FROM keeper_proposals p WHERE project_id=?1 AND status='open'";

/// Leaves out those that would merge into a memory the reader `?2` may not see.
const VISIBLE_SURVIVOR: &str =
    " AND (p.survivor_id IS NULL OR EXISTS (SELECT 1 FROM memories m WHERE m.id=p.survivor_id
           AND m.level='project' AND m.owner_id=?1 AND mc_memory_visible(m.category,m.sensitive,?2)))";

fn read_proposal(r: &rusqlite::Row<'_>) -> rusqlite::Result<Proposal> {
    Ok(Proposal {
        number: r.get(0)?,
        memory: r.get(1)?,
        revision: r.get(2)?,
        survivor: r.get::<_, Option<i64>>(3)?.zip(r.get(4)?),
        kind: r.get(5)?,
        payload: r.get(6)?,
        evidence: r.get(7)?,
        watched: r.get(8)?,
    })
}

/// The project's open proposals, without checking whether each can still be
/// answered. Without a reader, whatever memory each one names.
pub(super) fn all_open(
    conn: &Connection,
    project: &str,
    reader: Option<&Reader>,
) -> rusqlite::Result<Vec<Proposal>> {
    match reader {
        Some(reader) => conn
            .prepare_cached(&format!("{OPEN}{VISIBLE_SURVIVOR}"))?
            .query_map(params![project, reader.sql_arg()], read_proposal)?
            .collect(),
        None => conn
            .prepare_cached(OPEN)?
            .query_map([project], read_proposal)?
            .collect(),
    }
}

fn open(
    conn: &Connection,
    project: &str,
    memory: i64,
    reader: &Reader,
) -> rusqlite::Result<Option<Proposal>> {
    conn.query_row(
        &format!("{OPEN}{VISIBLE_SURVIVOR} AND p.memory_id=?3"),
        params![project, reader.sql_arg(), memory],
        read_proposal,
    )
    .optional()
}

/// The daily keeper list carries only a proposal's short fields, so `get`
/// shows the rest: the proposed text or merge target, the evidence with its
/// refs and prose, and the exact calls that accept or decline it.
pub fn describe_open(
    conn: &Connection,
    project: &str,
    memory: i64,
    reader: &Reader,
) -> Result<Option<String>, String> {
    Ok(open(conn, project, memory, reader)
        .map_err(display)?
        .map(|p| describe(memory, &p)))
}

fn describe(memory: i64, p: &Proposal) -> String {
    let heading = format!(
        "Open keeper proposal #{} for memory #{memory} ({}):",
        p.number, p.kind
    );
    let (Ok(payload), Ok(evidence)) = (
        serde_json::from_str::<Value>(&p.payload),
        serde_json::from_str::<Value>(&p.evidence),
    ) else {
        // Unreadable rows still show what is stored rather than nothing.
        return format!(
            "{heading}\nPayload: {}\nEvidence: {}",
            p.payload, p.evidence
        );
    };
    // The evidence record repeats the verdict's proof and evidence; prefer it
    // and fall back to the verdict for rows that only stored them there.
    let field = |name: &str| {
        [&evidence, &payload]
            .into_iter()
            .filter_map(|source| source.get(name))
            .find(|value| !value.is_null())
    };
    let cell = |value: &Value| {
        let text = value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_owned);
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let mut rows: Vec<Vec<String>> = Vec::new();
    for name in [
        "confidence",
        "proof",
        "note",
        "new_text",
        "into",
        "until",
        "until_date",
        "reasoning",
    ] {
        if let Some(value) = field(name) {
            rows.push(vec![name.to_owned(), cell(value)]);
        }
    }
    rows.push(vec![
        "accept".into(),
        accept_call(memory, p.number).to_string(),
    ]);
    rows.push(vec!["keep".into(), keep_call(memory, p.number).to_string()]);
    let mut parts = vec![heading, table(&["FIELD", "VALUE"], &rows)];
    let cited: Vec<Vec<String>> = field("evidence")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|entry| {
            Vec::from(
                ["kind", "ref", "shows"]
                    .map(|name| entry.get(name).map_or_else(|| "-".into(), &cell)),
            )
        })
        .collect();
    parts.push(if cited.is_empty() {
        "Evidence: none".into()
    } else {
        format!("Evidence:\n\n{}", table(&["KIND", "REF", "SHOWS"], &cited))
    });
    parts.join("\n\n")
}

/// A table in the layout `ctx_memory get` uses for memories: every column
/// but the last padded to its widest cell, cells joined by ` | `.
fn table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let last = headers.len() - 1;
    let widths: Vec<usize> = (0..last)
        .map(|column| {
            rows.iter()
                .map(|row| row[column].chars().count())
                .chain([headers[column].len()])
                .max()
                .unwrap_or(0)
        })
        .collect();
    let line = |row: &[String]| {
        let mut cells: Vec<String> = (0..last)
            .map(|column| format!("{:<width$}", row[column], width = widths[column]))
            .collect();
        cells.push(row[last].clone());
        cells.join(" | ")
    };
    let header: Vec<String> = headers.iter().map(|name| (*name).to_owned()).collect();
    let mut lines = vec![
        line(&header),
        widths
            .iter()
            .map(|width| "-".repeat(*width))
            .chain(["-".repeat(headers[last].len())])
            .collect::<Vec<_>>()
            .join("-+-"),
    ];
    lines.extend(rows.iter().map(|row| line(row)));
    lines.join("\n")
}

/// The row, if the keeper may change it. For a session it must also be in a
/// category that its pack has now and gives to the keeper; a list made for no
/// session knows no pack.
fn eligible_row(
    conn: &Connection,
    project: &str,
    memory: i64,
    now: i64,
    access: Option<Access<'_>>,
) -> rusqlite::Result<Option<Row>> {
    let row = match access {
        Some(access) => gate::row(conn, project, memory, access.reader)?,
        None => gate::stored_row(conn, memory)?,
    };
    Ok(row
        .filter(|row| row.active(project, now) && !row.protected)
        .filter(|row| {
            access.is_none_or(|access| {
                row.in_categories(access.categories.keeper())
                    && access
                        .categories
                        .facts()
                        .any(|category| category.id == row.memory.category_id)
            })
        }))
}

fn eligible(
    conn: &Connection,
    project: &str,
    memory: i64,
    now: i64,
    access: Access<'_>,
) -> Result<Row, String> {
    eligible_row(conn, project, memory, now, Some(access))
        .map_err(display)?
        .ok_or_else(|| Blocked::Memory(memory).error())
}

/// A proposal whose stored rows all passed the checks an answer makes.
pub struct Answerable {
    pub(super) source: Row,
    pub(super) survivor: Option<Row>,
    pub verdict: Verdict,
    watched: Vec<WatchedFile>,
}

/// Why a proposal can't be accepted although it is open.
pub(super) enum Blocked {
    /// One of its memories is not one the keeper may change for this session.
    Memory(i64),
    /// One of its memories changed since the keeper judged it.
    Revision(i64),
    Payload(i64),
}

impl Blocked {
    fn error(&self) -> String {
        match self {
            Self::Memory(id) => format!(
                "Error: Memory {id} is not an active, unprotected keeper memory of this project."
            ),
            Self::Revision(number) => {
                format!("Error: Proposal {number} is no longer at the recorded revision.")
            }
            Self::Payload(number) => {
                format!("Error: Proposal {number} has an inconsistent payload.")
            }
        }
    }
}

/// Check a proposal's stored rows. `accept` and the proposal pages both ask
/// this, so a page never shows a proposal that `accept` would refuse for them.
/// Without `access`, everything but the session's rights is checked.
pub(super) fn answerable(
    conn: &Connection,
    project: &str,
    p: &Proposal,
    now: i64,
    access: Option<Access<'_>>,
) -> rusqlite::Result<Result<Answerable, Blocked>> {
    let Some(source) = eligible_row(conn, project, p.memory, now, access)? else {
        return Ok(Err(Blocked::Memory(p.memory)));
    };
    let mut survivor = None;
    if let Some((id, _)) = p.survivor {
        survivor = eligible_row(conn, project, id, now, access)?;
        if survivor.is_none() {
            return Ok(Err(Blocked::Memory(id)));
        }
    }
    if source.memory.revision != p.revision
        || survivor.as_ref().map(|row| row.memory.revision)
            != p.survivor.map(|(_, revision)| revision)
    {
        return Ok(Err(Blocked::Revision(p.number)));
    }
    let (Ok(verdict), Ok(watched)) = (
        serde_json::from_str::<Verdict>(&p.payload),
        serde_json::from_str::<Vec<WatchedFile>>(&p.watched),
    ) else {
        return Ok(Err(Blocked::Payload(p.number)));
    };
    if verdict.id != p.memory
        || verdict.kind.name() != p.kind
        || !verdict.kind.changes_row()
        || verdict.into != p.survivor.map(|(id, _)| id)
        || (verdict.kind == Kind::Merge) != verdict.into.is_some()
        || verdict.into == Some(p.memory)
    {
        return Ok(Err(Blocked::Payload(p.number)));
    }
    Ok(Ok(Answerable {
        source,
        survivor,
        verdict,
        watched,
    }))
}

/// What happened since the review that ends a proposal without an answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outdated {
    WatchedFile,
    EndDate,
}

impl Answerable {
    pub(super) fn outdated(&self, policy: &Policy<'_>) -> Option<Outdated> {
        if !gate::watched_unchanged(&self.watched, policy.lines) {
            return Some(Outdated::WatchedFile);
        }
        self.verdict
            .until_date
            .filter(|date| *date < policy.today)
            .map(|_| Outdated::EndDate)
    }
}

/// Close an outdated proposal. After a passed end date the memory itself is
/// due for another look; after a file change its watches already make it due.
pub fn supersede(tx: &Transaction<'_>, p: &Proposal, outdated: Outdated) -> Result<(), String> {
    close(tx, p.number, "superseded")?;
    if outdated == Outdated::EndDate {
        tx.execute(
            "UPDATE keeper_memory_state SET last_revision=0 WHERE memory_id=?1",
            [p.memory],
        )
        .map_err(display)?;
    }
    Ok(())
}

fn not_open(memory: i64, proposal: i64) -> String {
    format!("Error: Proposal {proposal} is not the open proposal for memory {memory}.")
}

fn close(tx: &Transaction<'_>, proposal: i64, status: &str) -> Result<(), String> {
    tx.execute(
        "UPDATE keeper_proposals SET status=?2 WHERE proposal_id=?1 AND status='open'",
        params![proposal, status],
    )
    .map_err(display)?;
    Ok(())
}

/// Keep a memory as it is, in the write transaction the caller found it in,
/// and commit it.
pub fn keep(
    tx: Transaction<'_>,
    project: &str,
    memory: i64,
    number: Option<i64>,
    policy: &Policy<'_>,
    access: Access<'_>,
) -> Result<String, String> {
    let agent_named = mc_db::shared_changes::name_agent(&tx).map_err(display)?;
    // Declining a proposal only takes it away, so it works also after a change
    // of the pack that left the memory's category out.
    let row = match number {
        Some(_) => gate::row(&tx, project, memory, access.reader)
            .map_err(display)?
            .filter(|row| row.active(project, policy.now) && !row.protected)
            .ok_or_else(|| Blocked::Memory(memory).error())?,
        None => eligible(&tx, project, memory, policy.now, access)?,
    };
    let proposal = open(&tx, project, memory, access.reader).map_err(display)?;
    match (number, proposal) {
        (Some(number), Some(proposal)) if number == proposal.number => {}
        (Some(number), _) => return Err(not_open(memory, number)),
        (None, Some(_)) => {
            return Err(format!(
                "Error: Memory {memory} has an open proposal; include its proposal number to decline it."
            ))
        }
        (None, None) if row.open_proposal => {
            return Err("Error: This session cannot answer the open keeper proposal.".into());
        }
        (None, None) => {}
    }
    let merges = Siblings::into_kept(&tx, &row.memory).map_err(display)?;
    if let Some(number) = number {
        close(&tx, number, "declined")?;
    }
    let next = finalize::write_state(
        &tx,
        project,
        &row,
        &Saved {
            verdict: Verdict {
                id: memory,
                kind: Kind::Keep,
                confidence: 100,
                note: String::new(),
                into: None,
                new_text: None,
                until: None,
                until_date: None,
            },
            payload: Value::Null,
            evidence: Value::Null,
            watched: Vec::new(),
        },
        policy.today,
        State::Judged,
    )?;
    finalize::write_kept(&tx, &row, next, policy.now)?;
    merges.reopen(&tx, number).map_err(display)?;
    mc_db::shared_changes::commit_agent(tx, agent_named).map_err(display)?;
    Ok(match number {
        Some(number) => format!("Declined proposal {number}; kept memory [ID: {memory}]."),
        None => format!("Kept memory [ID: {memory}]."),
    })
}

/// Accept a proposal, in the write transaction the caller found its memory
/// in, and commit it.
pub fn accept(
    tx: Transaction<'_>,
    project: &str,
    memory: i64,
    number: i64,
    content: &str,
    policy: &Policy<'_>,
    access: Access<'_>,
) -> Result<String, String> {
    let agent_named = mc_db::shared_changes::name_agent(&tx).map_err(display)?;
    // Ask for the memory first: a memory the keeper may not change is refused
    // as such, whatever proposal number the call names.
    eligible(&tx, project, memory, policy.now, access)?;
    let p = open(&tx, project, memory, access.reader)
        .map_err(display)?
        .filter(|p| p.number == number)
        .ok_or_else(|| not_open(memory, number))?;
    let checked = answerable(&tx, project, &p, policy.now, Some(access))
        .map_err(display)?
        .map_err(|blocked| blocked.error())?;
    if let Some(outdated) = checked.outdated(policy) {
        supersede(&tx, &p, outdated)?;
        mc_db::shared_changes::commit_agent(tx, agent_named).map_err(display)?;
        let reason = match outdated {
            Outdated::WatchedFile => "a watched file changed or is missing",
            Outdated::EndDate => "until_date has already passed",
        };
        return Err(format!(
            "Error: Proposal {number} was superseded: {reason}."
        ));
    }
    let Answerable {
        source,
        survivor,
        mut verdict,
        ..
    } = checked;
    if let Some(date) = verdict.until_date {
        if end_of_date_ms(&date.to_string()).is_none() {
            return Err(format!(
                "Error: Proposal {number} has no local expiry for its until_date."
            ));
        }
    }

    let edited = !content.is_empty();
    if edited {
        match verdict.kind {
            Kind::Rewrite | Kind::Shorten => {}
            Kind::Merge if verdict.new_text.is_some() => {}
            _ => {
                return Err(format!(
                    "Error: Proposal {number} cannot be accepted with edited text."
                ))
            }
        }
        verdict.new_text = Some(content.to_owned());
    }
    let mut evidence: Value = serde_json::from_str(&p.evidence).map_err(display)?;
    if let Some(other) =
        siblings::text_changed_by(&evidence).filter(|_| !edited && verdict.new_text.is_some())
    {
        // Each of the two texts was written for the memory's earlier text, so
        // this one doesn't have what the accepted one added. Only somebody who
        // reads both can put them together.
        let target = verdict.into.unwrap_or(memory);
        return Err(format!(
            "Error: Proposal {number} would overwrite the text that proposal {other} of the same keeper run gave memory {target}. It stays open: read memory {target}, then accept it again with content set to one text that keeps both."
        ));
    }
    if let Some(text) = verdict.new_text.as_deref() {
        let target = survivor.as_ref().map_or(&source.memory, |row| &row.memory);
        match gate::text(&tx, target, text).map_err(display)? {
            Err(TextError::Length) => {
                return Err("Error: Text must contain 1 to 20,000 characters.".into())
            }
            Err(TextError::Duplicate(id)) => {
                if gate::readable(&tx, project, id, access.reader).map_err(display)? != Some(true) {
                    return Err("Error: This text is already stored.".into());
                }
                return Err(format!("Error: The same text is live as ID {id}."));
            }
            Ok(_) => {}
        }
    }

    let evidence_fields = evidence
        .as_object_mut()
        .ok_or("Invalid keeper proposal evidence")?;
    evidence_fields.insert("proposal_id".into(), json!(number));
    evidence_fields.insert("accepted_with_edit".into(), json!(edited));
    let siblings = match verdict.kind {
        Kind::Rewrite | Kind::Shorten | Kind::End => Some(&source),
        Kind::Merge => survivor.as_ref(),
        _ => None,
    }
    .map(|row| Siblings::read(&tx, number, &row.memory))
    .transpose()
    .map_err(display)?;
    // Close the accepted proposal before writing either row, so their revision
    // bumps supersede other open proposals but not the one being accepted.
    close(&tx, number, "accepted")?;
    finalize::write_change(
        &tx,
        Change {
            verdict: &verdict,
            key: &format!("keeper-accept:{number}"),
            project,
            evidence,
            today: policy.today,
            now: policy.now,
            writer: finalize::Writer::Accept,
        },
    )
    .map_err(display)?
    .ok_or("Error: The proposal could not be recorded; nothing was changed.")?;
    if matches!(verdict.kind, Kind::Retire | Kind::Merge) {
        // An agent archives it by accepting, as with its own tool.
        mc_db::memory_writes::archive_copies(&tx, memory, false).map_err(display)?;
    }
    if let Some(siblings) = siblings {
        siblings.reopen(&tx, Some(number)).map_err(display)?;
    }
    mc_db::shared_changes::commit_agent(tx, agent_named).map_err(display)?;
    let edit = if edited { " with edited text" } else { "" };
    Ok(format!(
        "Accepted proposal {number}{edit} for memory [ID: {memory}]."
    ))
}

/// The open proposals the reader may see, each with its stored watches.
fn watches(
    conn: &Connection,
    project: &str,
    reader: &Reader,
) -> rusqlite::Result<Vec<(i64, String)>> {
    conn.prepare_cached(
        "SELECT proposal_id,watched_files_json FROM keeper_proposals p
           JOIN memories m ON m.id=p.memory_id
          WHERE p.project_id=?1 AND p.status='open' AND m.level='project' AND m.owner_id=?1
            AND mc_memory_visible(m.category,m.sensitive,?2)
            AND (p.survivor_id IS NULL OR EXISTS (SELECT 1 FROM memories s WHERE s.id=p.survivor_id
              AND s.level='project' AND s.owner_id=?1 AND mc_memory_visible(s.category,s.sensitive,?2)))",
    )?
    .query_map(params![project, reader.sql_arg()], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })?
    .collect()
}

/// Close proposals whose evidence no longer matches before nightly selection.
/// The existing keeper state retains those watches so selection sees the change.
///
/// The files are read and hashed while the store is free for others, and only
/// a night that found a changed one writes.
pub fn recheck_watches(
    db: &ContextDb,
    project: &str,
    lines: Option<&Lines>,
    reader: &Reader,
) -> Result<(), String> {
    let watched = db
        .with_connection(|conn| watches(conn, project, reader))
        .map_err(display)?;
    let mut changed = Vec::new();
    for (number, raw) in watched {
        let files: Vec<WatchedFile> = serde_json::from_str(&raw).map_err(display)?;
        if !gate::watched_unchanged(&files, lines) {
            changed.push((number, raw));
        }
    }
    if changed.is_empty() {
        return Ok(());
    }
    atomic(db, |tx| {
        // Leave alone what was answered, hidden or given other watches while
        // the files were read.
        let still: HashSet<_> = watches(tx, project, reader)
            .map_err(display)?
            .into_iter()
            .collect();
        for proposal in changed.iter().filter(|proposal| still.contains(*proposal)) {
            close(tx, proposal.0, "superseded")?;
        }
        Ok(())
    })
}

#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
#[path = "proposals_fixture_tests.rs"]
pub mod tests;
