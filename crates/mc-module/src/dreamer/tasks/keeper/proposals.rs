//! Read and answer the keeper's local proposals through `ctx_memory`.

use chrono::NaiveDate;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::{json, Value};

use super::finalize::{self, Change, Saved, State};
use super::gate::{self, Kind, Row, TextError, Verdict};
use super::lines::Lines;
use super::mirror::WatchedFile;
use super::session::display;
use crate::memory_categories::Categories;
use crate::memory_profile::visibility::Reader;
use crate::summary::two_pass::envelope::end_of_date_ms;

pub(crate) const OTHER_COMPUTER: &str = "the keeper for this project runs on another computer";

fn printed_call(action: &str, memory: i64, number: i64) -> Value {
    json!({"action": action, "content": "", "category": "", "ids": [memory, number]})
}

pub(crate) fn accept_call(memory: i64, proposal: i64) -> Value {
    printed_call("accept", memory, proposal)
}

pub(crate) fn keep_call(memory: i64, proposal: i64) -> Value {
    printed_call("keep", memory, proposal)
}

pub(crate) fn restore_call(memory: i64, revision: i64) -> Value {
    printed_call("restore", memory, revision)
}

pub(crate) struct Policy<'a> {
    pub(crate) today: NaiveDate,
    pub(crate) now: i64,
    pub(crate) lines: Option<&'a Lines>,
}

#[derive(Clone, Copy)]
pub(crate) struct Access<'a> {
    pub(crate) reader: &'a Reader,
    pub(crate) categories: &'a Categories,
}

struct Proposal {
    number: i64,
    revision: i64,
    survivor: Option<(i64, i64)>,
    kind: String,
    payload: String,
    evidence: String,
    watched: String,
}

fn open(
    conn: &Connection,
    project: &str,
    memory: i64,
    reader: &Reader,
) -> rusqlite::Result<Option<Proposal>> {
    conn.query_row(
        "SELECT proposal_id,memory_revision,survivor_id,survivor_revision,verdict_kind,
                payload_json,evidence_json,watched_files_json
           FROM keeper_proposals p WHERE project_id=?1 AND memory_id=?2 AND status='open'
             AND (p.survivor_id IS NULL OR EXISTS (SELECT 1 FROM memories m WHERE m.id=p.survivor_id
               AND m.level='project' AND m.owner_id=?1 AND mc_memory_visible(m.category,m.sensitive,?3)))",
        params![project, memory, reader.sql_arg()],
        |r| {
            let survivor = r.get::<_, Option<i64>>(2)?.zip(r.get(3)?);
            Ok(Proposal {
                number: r.get(0)?,
                revision: r.get(1)?,
                survivor,
                kind: r.get(4)?,
                payload: r.get(5)?,
                evidence: r.get(6)?,
                watched: r.get(7)?,
            })
        },
    )
    .optional()
}

/// The daily keeper list carries only a proposal's short fields, so `get`
/// shows the rest: the proposed text or merge target, the evidence with its
/// refs and prose, and the exact calls that accept or decline it.
pub(crate) fn describe_open(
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

fn eligible(
    conn: &Connection,
    project: &str,
    memory: i64,
    now: i64,
    access: Access<'_>,
) -> Result<Row, String> {
    gate::row(conn, project, memory, access.reader)
        .map_err(display)?
        .filter(|row| row.active(project, now) && !row.protected && row.in_categories())
        .filter(|row| access.categories.facts().any(|category| category.id == row.memory.category_id))
        .ok_or_else(|| format!("Error: Memory {memory} is not an active, unprotected keeper memory of this project."))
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

#[cfg_attr(test, allow(dead_code))]
pub(crate) fn keep(
    conn: &mut Connection,
    project: &str,
    memory: i64,
    number: Option<i64>,
    policy: &Policy<'_>,
    access: Access<'_>,
) -> Result<String, String> {
    keep_observed(
        conn,
        project,
        memory,
        number,
        policy,
        access,
        #[cfg(test)]
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn keep_observed(
    conn: &mut Connection,
    project: &str,
    memory: i64,
    number: Option<i64>,
    policy: &Policy<'_>,
    access: Access<'_>,
    #[cfg(test)] placement: Option<&mut Option<crate::memory_writes::Placement>>,
) -> Result<String, String> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(display)?;
    let row = eligible(&tx, project, memory, policy.now, access)?;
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
    if let Some(number) = number {
        close(&tx, number, "declined")?;
    }
    tx.execute(
        "UPDATE memories SET verified_at=?2 WHERE id=?1",
        params![memory, policy.now],
    )
    .map_err(display)?;
    finalize::write_state(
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
    tx.commit().map_err(display)?;
    #[cfg(test)]
    if let Some(placement) = placement {
        *placement = Some(crate::memory_writes::Placement::of(&row.memory, true));
    }
    Ok(match number {
        Some(number) => format!("Declined proposal {number}; kept memory [ID: {memory}]."),
        None => format!("Kept memory [ID: {memory}]."),
    })
}

#[cfg_attr(test, allow(dead_code))]
pub(crate) fn accept(
    conn: &mut Connection,
    project: &str,
    memory: i64,
    number: i64,
    content: &str,
    policy: &Policy<'_>,
    access: Access<'_>,
) -> Result<String, String> {
    accept_observed(
        conn,
        project,
        memory,
        number,
        content,
        policy,
        access,
        #[cfg(test)]
        None,
    )
}

#[cfg(test)]
pub(crate) struct Accepted {
    pub(crate) source: crate::memory_writes::Placement,
    pub(crate) affects_survivor: bool,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn accept_observed(
    conn: &mut Connection,
    project: &str,
    memory: i64,
    number: i64,
    content: &str,
    policy: &Policy<'_>,
    access: Access<'_>,
    #[cfg(test)] accepted: Option<&mut Option<Accepted>>,
) -> Result<String, String> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(display)?;
    let source = eligible(&tx, project, memory, policy.now, access)?;
    let p = open(&tx, project, memory, access.reader)
        .map_err(display)?
        .filter(|p| p.number == number)
        .ok_or_else(|| not_open(memory, number))?;
    let survivor = p
        .survivor
        .map(|(id, revision)| {
            eligible(&tx, project, id, policy.now, access).map(|row| (row, revision))
        })
        .transpose()?;
    if source.memory.revision != p.revision
        || survivor
            .as_ref()
            .is_some_and(|(row, revision)| row.memory.revision != *revision)
    {
        return Err(format!(
            "Error: Proposal {number} is no longer at the recorded revision."
        ));
    }
    let mut verdict: Verdict = serde_json::from_str(&p.payload).map_err(display)?;
    if verdict.id != memory
        || verdict.kind.name() != p.kind
        || !verdict.kind.changes_row()
        || verdict.into != p.survivor.map(|(id, _)| id)
        || (verdict.kind == Kind::Merge) != verdict.into.is_some()
        || verdict.into == Some(memory)
    {
        return Err(format!(
            "Error: Proposal {number} has an inconsistent payload."
        ));
    }
    let watched: Vec<WatchedFile> = serde_json::from_str(&p.watched).map_err(display)?;
    if !gate::watched_unchanged(&watched, policy.lines) {
        close(&tx, number, "superseded")?;
        tx.commit().map_err(display)?;
        return Err(format!(
            "Error: Proposal {number} was superseded: a watched file changed or is missing."
        ));
    }
    if let Some(date) = verdict.until_date {
        if date < policy.today {
            close(&tx, number, "superseded")?;
            tx.execute(
                "UPDATE keeper_memory_state SET last_revision=0 WHERE memory_id=?1",
                [memory],
            )
            .map_err(display)?;
            tx.commit().map_err(display)?;
            return Err(format!(
                "Error: Proposal {number} was superseded: until_date has already passed."
            ));
        }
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
    if let Some(text) = verdict.new_text.as_deref() {
        let target = survivor
            .as_ref()
            .map_or(&source.memory, |(row, _)| &row.memory);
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

    let mut evidence: Value = serde_json::from_str(&p.evidence).map_err(display)?;
    let evidence_fields = evidence
        .as_object_mut()
        .ok_or("Invalid keeper proposal evidence")?;
    evidence_fields.insert("proposal_id".into(), json!(number));
    evidence_fields.insert("accepted_with_edit".into(), json!(edited));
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
    tx.commit().map_err(display)?;
    #[cfg(test)]
    if let Some(accepted) = accepted {
        *accepted = Some(Accepted {
            source: crate::memory_writes::Placement::of(&source.memory, true),
            affects_survivor: survivor.is_some(),
        });
    }
    let edit = if edited { " with edited text" } else { "" };
    Ok(format!(
        "Accepted proposal {number}{edit} for memory [ID: {memory}]."
    ))
}

/// Close proposals whose evidence no longer matches before nightly selection.
/// The existing keeper state retains those watches so selection sees the change.
pub(crate) fn recheck_watches(
    tx: &Transaction<'_>,
    project: &str,
    lines: Option<&Lines>,
    reader: &Reader,
) -> Result<(), String> {
    let watched = {
        let mut query = tx.prepare_cached(
            "SELECT proposal_id,watched_files_json FROM keeper_proposals p
              JOIN memories m ON m.id=p.memory_id
             WHERE p.project_id=?1 AND p.status='open' AND m.level='project' AND m.owner_id=?1
               AND mc_memory_visible(m.category,m.sensitive,?2)
               AND (p.survivor_id IS NULL OR EXISTS (SELECT 1 FROM memories s WHERE s.id=p.survivor_id
                 AND s.level='project' AND s.owner_id=?1 AND mc_memory_visible(s.category,s.sensitive,?2)))",
        ).map_err(display)?;
        let rows = query
            .query_map(params![project, reader.sql_arg()], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(display)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(display)?
    };
    for (number, raw) in watched {
        let files: Vec<WatchedFile> = serde_json::from_str(&raw).map_err(display)?;
        if !gate::watched_unchanged(&files, lines) {
            close(tx, number, "superseded")?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "proposals_tests.rs"]
pub(crate) mod tests;
