//! Seal one immutable daily list per project and local date, independently of delivery.

use chrono::NaiveDate;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::Serialize;
use serde_json::{json, Value};

use super::{offers, page, proposals, session::display};
use crate::{context_db::ContextDb, docs_proposals, summary::two_pass::envelope::end_of_date_ms};

pub(crate) const EVENT_NAME: &str = "memory_keeper_list";
pub(crate) const EVENT_VERSION: u32 = 1;
const MAX_BODY_BYTES: usize = 24 * 1024;

pub(crate) fn event_declaration() -> subc_protocol::manifest::EventDeclaration {
    subc_protocol::manifest::EventDeclaration::new(EVENT_NAME, EVENT_VERSION)
        .with_headers(docs_proposals::EVENT_HEADERS.map(str::to_owned).into())
        .with_summary(Some("the daily list of memory suggestions is ready".into()))
}

#[derive(Debug)]
pub(crate) struct Event {
    pub(crate) project: String,
    date: String,
    pub(crate) body: String,
    pub(crate) digest: String,
    pub(crate) publication_state: String,
}

impl Event {
    pub(crate) fn key(&self) -> String {
        format!("{}:{}", self.project, self.date)
    }
}

fn event(row: &rusqlite::Row<'_>) -> rusqlite::Result<Event> {
    Ok(Event {
        project: row.get(0)?,
        date: row.get(1)?,
        body: row.get(2)?,
        digest: row.get(3)?,
        publication_state: row.get(4)?,
    })
}

const EVENT_COLUMNS: &str = "project_id, list_date, body, body_digest, publication_state";

pub(crate) fn by_key(conn: &Connection, key: &str) -> rusqlite::Result<Option<Event>> {
    let Some((project, date)) = key.rsplit_once(':') else {
        return Ok(None);
    };
    conn.query_row(
        &format!(
            "SELECT {EVENT_COLUMNS} FROM keeper_daily_lists
            WHERE project_id=?1 AND list_date=?2 AND sealed=1 AND body IS NOT NULL"
        ),
        params![project, date],
        event,
    )
    .optional()
}

pub(crate) fn unpublished(
    conn: &Connection,
    limit: usize,
    now: i64,
) -> rusqlite::Result<Vec<Event>> {
    // Lists record the day, not the time they were made ready to send. A new
    // list on the restore day also waits, but remains readable meanwhile.
    let cutoff = mc_db::restored_notices::held_before(conn, now)?;
    conn.prepare_cached(&format!(
        "SELECT {EVENT_COLUMNS} FROM keeper_daily_lists
        WHERE publication_state='pending'
          AND (?2 IS NULL OR list_date > date(?2 / 1000, 'unixepoch', 'localtime'))
        ORDER BY list_date, project_id LIMIT ?1"
    ))?
    .query_map(params![limit as i64, cutoff], event)?
    .collect()
}

pub(crate) fn mark_published(conn: &Connection, sent: &Event) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE keeper_daily_lists SET publication_state='published'
          WHERE project_id=?1 AND list_date=?2 AND publication_state='pending'
            AND body=?3 AND body_digest=?4",
        params![sent.project, sent.date, sent.body, sent.digest],
    )?;
    Ok(())
}

#[derive(Default, Serialize)]
struct Body<'a> {
    project_id: &'a str,
    list_date: &'a str,
    proposals: Vec<Value>,
    changes: Vec<Value>,
    could_not_decide: Vec<Value>,
    /// How many proposals of the project wait for an answer, without those left
    /// out (see [`left_out`]), and the call that reads them all. The body holds
    /// only the first of them, and a notice built from it fewer still.
    #[serde(skip_serializing_if = "Option::is_none")]
    open: Option<Value>,
}

impl Body<'_> {
    fn part(&mut self, kind: &str) -> Result<&mut Vec<Value>, String> {
        match kind {
            "proposal" => Ok(&mut self.proposals),
            "change" => Ok(&mut self.changes),
            "undecided" => Ok(&mut self.could_not_decide),
            _ => Err(format!("unknown keeper list item kind {kind}")),
        }
    }
}

fn required_id(payload: &Value, field: &str) -> Result<i64, String> {
    payload[field]
        .as_i64()
        .ok_or_else(|| format!("keeper list item missing {field}"))
}

/// Proposal and change items keep their small fields and drop the texts and
/// the evidence record, so one body can list several times more decisions.
/// The stored item keeps the full payload, and `ctx_memory get` shows an open
/// proposal in full. The evidence record's `note`, `proof` and `local_date`
/// are short, so they are copied to the top level first.
fn compact(payload: &mut Value, copied: &[&str]) {
    let fields = payload.as_object_mut().expect("rendered an item object");
    let evidence = fields.remove("evidence");
    for field in copied {
        let value = evidence.as_ref().and_then(|evidence| evidence.get(*field));
        if let Some(value) = value.filter(|value| !value.is_null()) {
            fields.insert((*field).to_owned(), value.clone());
        }
    }
    fields.remove("old_text");
    fields.remove("new_text");
}

fn render(kind: &str, raw: &str) -> Result<Value, String> {
    let mut payload: Value = serde_json::from_str(raw).map_err(display)?;
    let id = required_id(&payload, "id")?;
    match kind {
        "proposal" => {
            let number = required_id(&payload, "proposal_id")?;
            compact(&mut payload, &["note", "proof"]);
            payload["calls"] = json!({
                "accept": proposals::accept_call(id, number),
                "decline": proposals::keep_call(id, number),
            });
        }
        "change" => {
            compact(&mut payload, &["note", "local_date"]);
            if let Some(revision) = payload["archived_revision"].as_i64() {
                payload["calls"] = json!({"restore": proposals::restore_call(id, revision)});
            }
        }
        _ => {}
    }
    Ok(payload)
}

fn truncate(payload: &Value, budget: usize) -> Result<Value, String> {
    let evidence = payload.get("evidence").map(Value::to_string);
    let mut base = payload.clone();
    for field in ["reason", "note", "old_text", "new_text", "evidence"] {
        base.as_object_mut()
            .expect("rendered an item object")
            .remove(field);
    }
    base["truncated"] = json!(format!("See ctx_memory get for memory {}", payload["id"]));
    // Measure escaped JSON, not raw strings: a control character can cost
    // six bytes on the wire. Share the space among the excerpts.
    let render_at = |limit: usize| {
        let mut item = base.clone();
        let prefix = |text: &str| json!(&text[..text.floor_char_boundary(limit)]);
        for field in ["reason", "note", "old_text", "new_text"] {
            if let Some(value) = payload.get(field) {
                item[field] = value.as_str().map_or_else(|| value.clone(), prefix);
            }
        }
        if let Some(evidence) = &evidence {
            item["evidence_excerpt"] = prefix(evidence);
        }
        item
    };
    let mut best = render_at(0);
    if best.to_string().len() > budget {
        return Err("keeper list item exceeds the body cap without its excerpts".into());
    }
    let (mut low, mut high) = (0, budget + 1);
    while high - low > 1 {
        let mid = low + (high - low) / 2;
        let item = render_at(mid);
        if item.to_string().len() <= budget {
            best = item;
            low = mid;
        } else {
            high = mid;
        }
    }
    Ok(best)
}

struct Included {
    item: i64,
    proposal: Option<i64>,
    reask: bool,
}

/// One item that may go into the body. `proposal` is its open proposal, and
/// absent for a change or an undecided memory.
struct Due {
    item: i64,
    proposal: Option<i64>,
    reviewed: String,
    reask: bool,
}

/// Put the newest review's proposals first and the ones asked before last, so
/// a large backlog can't keep the latest proposals off the list. Changes and
/// undecided memories stay exactly where they were: only the proposals trade
/// places with each other.
fn newest_proposals_first(due: &[Due]) -> impl Iterator<Item = &Due> {
    let mut proposals: Vec<&Due> = due.iter().filter(|item| item.proposal.is_some()).collect();
    // The sort is stable, so proposals of one date, and all re-asks, keep the
    // order they came in.
    proposals.sort_by(|a, b| {
        a.reask.cmp(&b.reask).then_with(|| {
            if a.reask {
                std::cmp::Ordering::Equal
            } else {
                b.reviewed.cmp(&a.reviewed)
            }
        })
    });
    let mut proposals = proposals.into_iter();
    due.iter().map(move |item| match item.proposal {
        Some(_) => proposals.next().expect("one proposal per proposal place"),
        None => item,
    })
}

fn collect(
    tx: &Transaction<'_>,
    body: &mut Body<'_>,
    listed: bool,
    left_out: &[i64],
) -> Result<Vec<Included>, String> {
    let envelope = serde_json::to_string(body).map_err(display)?.len();
    let mut bytes = envelope;
    // The latest copy of a proposal supplies its next re-ask. Sort it by
    // when it first became due, even if an earlier body had no room for it.
    let mut stmt = tx.prepare_cached(
        "SELECT i.item_id, p.proposal_id, i.pass_date, i.list_date IS NOT NULL
           FROM keeper_list_items i
           LEFT JOIN keeper_proposals p ON i.kind='proposal'
             AND p.proposal_id=json_extract(i.payload_json,'$.proposal_id') AND p.project_id=i.project_id
          WHERE i.project_id=?1 AND i.pass_date<=?2 AND (
                (i.kind<>'proposal' AND i.list_date IS NULL) OR
                (?3 AND p.status='open' AND (
                    (i.list_date IS NULL AND p.last_listed_date IS NULL) OR
                    (i.list_date=p.last_listed_date AND date(i.list_date,'+7 days')<=?2))))
          ORDER BY COALESCE(date(i.list_date,'+7 days'),i.pass_date), i.item_id",
    ).map_err(display)?;
    let mut due = stmt
        .query_map(params![body.project_id, body.list_date, listed], |row| {
            Ok(Due {
                item: row.get(0)?,
                proposal: row.get(1)?,
                reviewed: row.get(2)?,
                reask: row.get(3)?,
            })
        })
        .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
        .map_err(display)?;
    // An item left out here is not marked as listed, so it stays due.
    due.retain(|item| {
        item.proposal
            .is_none_or(|number| !left_out.contains(&number))
    });
    let mut stored = tx
        .prepare_cached("SELECT kind, payload_json FROM keeper_list_items WHERE item_id=?1")
        .map_err(display)?;
    let mut included = Vec::new();
    for next in newest_proposals_first(&due) {
        let (kind, raw): (String, String) = stored
            .query_row([next.item], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(display)?;
        let mut item = render(&kind, &raw)?;
        let mut size = item.to_string().len();
        if envelope.saturating_add(size) > MAX_BODY_BYTES {
            let budget = MAX_BODY_BYTES
                .checked_sub(envelope)
                .ok_or("keeper list envelope exceeds the body cap")?;
            item = truncate(&item, budget)?;
            size = item.to_string().len();
        }
        let part = body.part(&kind)?;
        let cost = size + usize::from(!part.is_empty());
        if bytes + cost > MAX_BODY_BYTES {
            // Do not skip ahead to a smaller item in another part.
            break;
        }
        bytes += cost;
        part.push(item);
        included.push(Included {
            item: next.item,
            proposal: next.proposal,
            reask: next.reask,
        });
    }
    Ok(included)
}

/// The open proposals this date's list leaves out: those that contradict a
/// newer one, and an outdated newer one that would have held others back. The
/// list is for the whole project, not for one session, so no session's rights
/// are checked, and it doesn't look at the project's files.
fn left_out(tx: &Transaction<'_>, project: &str, date: NaiveDate) -> rusqlite::Result<Vec<i64>> {
    let started = date
        .pred_opt()
        .and_then(|before| end_of_date_ms(&before.to_string()));
    let policy = proposals::Policy {
        today: date,
        now: started.unwrap_or(0),
        lines: None,
    };
    let candidates = offers::candidates(tx, project, policy.now, None)?;
    let offers = offers::choose(&candidates, &policy);
    let outdated = offers.outdated.iter().map(|(proposal, _)| proposal.number);
    Ok(offers.held_back.iter().copied().chain(outdated).collect())
}

fn open_proposals(
    tx: &Transaction<'_>,
    project: &str,
    left_out: usize,
) -> rusqlite::Result<Option<Value>> {
    let count: i64 = tx.query_row(
        "SELECT COUNT(*) FROM keeper_proposals WHERE project_id=?1 AND status='open'",
        [project],
        |row| row.get(0),
    )?;
    let count = count - left_out as i64;
    Ok((count > 0).then(|| json!({"count": count, "read": page::read_call()})))
}

/// Record that an item was shown on `date`. A proposal shown before keeps its
/// earlier item and gets a copy for the new date.
fn put_on_list(
    tx: &Transaction<'_>,
    item: i64,
    proposal: Option<i64>,
    reask: bool,
    date: &str,
) -> rusqlite::Result<()> {
    if reask {
        tx.execute(
            "INSERT INTO keeper_list_items(project_id,pass_date,list_date,kind,payload_json)
             SELECT project_id,pass_date,?2,kind,payload_json FROM keeper_list_items WHERE item_id=?1",
            params![item, date],
        )?;
        // Hard deletion uses the item links to retract every affected
        // body, including a re-ask made from an earlier item.
        tx.execute(
            "INSERT INTO keeper_list_item_memories(item_id,memory_id)
             SELECT ?2,memory_id FROM keeper_list_item_memories WHERE item_id=?1",
            params![item, tx.last_insert_rowid()],
        )?;
    } else {
        tx.execute(
            "UPDATE keeper_list_items SET list_date=?2 WHERE item_id=?1",
            params![item, date],
        )?;
    }
    if let Some(proposal) = proposal {
        tx.execute(
            "UPDATE keeper_proposals SET last_listed_date=?2 WHERE proposal_id=?1",
            params![proposal, date],
        )?;
    }
    Ok(())
}

/// Count proposals an agent read outside the daily body as listed on `date`,
/// so the next bodies don't bring them again before their seven days are over.
pub(super) fn mark_read(
    tx: &Transaction<'_>,
    project: &str,
    shown: &[i64],
    date: NaiveDate,
) -> rusqlite::Result<()> {
    let date = date.to_string();
    // An item's list date must name a row here. Leave the row unsealed, so the
    // date can still get its body.
    tx.execute(
        "INSERT INTO keeper_daily_lists(project_id,list_date,sealed) VALUES (?1,?2,0)
         ON CONFLICT(project_id,list_date) DO NOTHING",
        params![project, date],
    )?;
    // Find the item through its memory: only that lookup has an index.
    let mut latest = tx.prepare_cached(
        "SELECT i.item_id, i.list_date IS NOT NULL
           FROM keeper_proposals p
           JOIN keeper_list_item_memories m ON m.memory_id=p.memory_id
           JOIN keeper_list_items i ON i.item_id=m.item_id
          WHERE p.proposal_id=?1 AND (p.last_listed_date IS NULL OR p.last_listed_date<?2)
            AND i.project_id=p.project_id AND i.kind='proposal'
            AND json_extract(i.payload_json,'$.proposal_id')=p.proposal_id
          ORDER BY i.item_id DESC LIMIT 1",
    )?;
    for &number in shown {
        let item = latest
            .query_row(params![number, date], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        if let Some((item, reask)) = item {
            put_on_list(tx, item, Some(number), reask, &date)?;
        }
    }
    Ok(())
}

/// Seal even an empty pass date so late finalizations cannot reopen it. The
/// item assignments and re-ask date are committed with the exact body bytes.
pub(crate) fn seal(
    db: &ContextDb,
    project: &str,
    date: NaiveDate,
    listed: bool,
) -> Result<(), String> {
    let day = date;
    let date = date.to_string();
    db.with_connection(|conn| {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(display)?;
        let sealed: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM keeper_daily_lists WHERE project_id=?1 AND list_date=?2 AND sealed=1)",
            params![project, date], |row| row.get(0),
        ).map_err(display)?;
        if sealed {
            return Ok(());
        }
        // A project the keeper no longer runs for can't read or answer them.
        let (open, left_out) = if listed {
            let left_out = left_out(&tx, project, day).map_err(display)?;
            (open_proposals(&tx, project, left_out.len()).map_err(display)?, left_out)
        } else {
            (None, Vec::new())
        };
        let mut body = Body { project_id: project, list_date: &date, open, ..Body::default() };
        let included = collect(&tx, &mut body, listed, &left_out)?;
        if included.is_empty() && !listed {
            return Ok(());
        }
        let body = (!included.is_empty()).then(|| serde_json::to_string(&body)).transpose().map_err(display)?;
        let digest = body.as_ref().map(|body| docs_proposals::sha256(body.as_bytes()));
        let state = body.as_ref().map(|_| "pending");
        tx.execute(
            "INSERT INTO keeper_daily_lists(project_id,list_date,sealed,body,body_digest,publication_state)
             VALUES (?1,?2,1,?3,?4,?5)
             ON CONFLICT(project_id,list_date) DO UPDATE SET
               sealed=1,body=excluded.body,body_digest=excluded.body_digest,publication_state=excluded.publication_state",
            params![project,date,body,digest,state],
        ).map_err(display)?;
        for Included { item, proposal, reask } in included {
            put_on_list(&tx, item, proposal, reask, &date).map_err(display)?;
        }
        tx.commit().map_err(display)
    })
}

/// Starting a new pass seals older dates before the new pass can do work,
/// including dates whose sessions are not done.
pub(crate) fn seal_earlier(db: &ContextDb, project: &str, date: NaiveDate) -> Result<(), String> {
    let dates = db.with_connection(|conn| -> rusqlite::Result<Vec<String>> {
        conn.prepare_cached(
            "SELECT DISTINCT p.pass_date FROM keeper_passes p
              WHERE p.project_id=?1 AND p.pass_date<?2 AND NOT EXISTS (
                SELECT 1 FROM keeper_daily_lists l WHERE l.project_id=p.project_id AND l.list_date=p.pass_date AND l.sealed=1)
              ORDER BY p.pass_date",
        )?.query_map(params![project,date.to_string()], |row| row.get(0))?.collect()
    }).map_err(display)?;
    for date in dates {
        seal(db, project, date.parse().map_err(display)?, true)?;
    }
    Ok(())
}

/// Publish-ready work is independent of model scheduling or project setup.
pub(crate) fn on_tick(
    db: &ContextDb,
    date: NaiveDate,
    listed: impl Fn(&str) -> bool,
) -> Result<(), String> {
    let (finished, queued) = db.with_connection(|conn| -> rusqlite::Result<_> {
        let finished = conn.prepare_cached(
            "SELECT DISTINCT p.project_id,p.pass_date FROM keeper_passes p
              WHERE p.status IN ('closed','finalized') AND p.pass_date<=?1
                AND NOT EXISTS (SELECT 1 FROM keeper_daily_lists l
                    WHERE l.project_id=p.project_id AND l.list_date=p.pass_date AND l.sealed=1)
                AND NOT EXISTS (SELECT 1 FROM keeper_passes other JOIN keeper_sessions s USING (run_id)
                    WHERE other.project_id=p.project_id AND other.pass_date=p.pass_date AND s.status IN ('planned','started'))
              ORDER BY p.pass_date,p.project_id",
        )?.query_map([date.to_string()], |row| Ok((row.get::<_, String>(0)?,row.get::<_, String>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
        let queued = conn.prepare_cached(
            "SELECT DISTINCT i.project_id FROM keeper_list_items i
              WHERE i.kind<>'proposal' AND i.list_date IS NULL AND i.pass_date<=?1
                AND NOT EXISTS (SELECT 1 FROM keeper_daily_lists l
                    WHERE l.project_id=i.project_id AND l.list_date=?1 AND l.sealed=1)
              ORDER BY i.project_id",
        )?.query_map([date.to_string()], |row| row.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok((finished, queued))
    }).map_err(display)?;
    for (project, pass_date) in finished {
        if listed(&project) {
            seal(db, &project, pass_date.parse().map_err(display)?, true)?;
        }
    }
    for project in queued {
        if !listed(&project) {
            seal(db, &project, date, false)?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "daily_list_tests.rs"]
mod tests;
