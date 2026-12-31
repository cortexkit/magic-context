use std::collections::BTreeSet;

use mc_share::{Change, Content, Entropy, Lease, Rank, Version};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde_json::{Map, Value};

use crate::{
    context_db::{Change as DbChange, ContextDb},
    replica_projection::{settle_fact, Fact},
    replica_writer,
    shared_store::{clear_undisplayed, is_undisplayed, records},
};

use super::{build_body, may_leave, BatchBudget, ProjectEligibility, BATCH_ROWS};

#[derive(Default)]
pub(crate) struct Settled {
    pub(crate) rows: usize,
    changed: Vec<DbChange>,
}

impl Settled {
    pub(crate) fn committed(self, db: &ContextDb) -> usize {
        for change in self.changed {
            db.changed(change);
        }
        self.rows
    }
}

pub(crate) struct Note {
    pub(crate) kind: String,
    pub(crate) local_id: i64,
    revision: i64,
    pub(crate) change: String,
    actor: Option<String>,
    lease: Option<Lease>,
    noted_at: i64,
}

pub(crate) fn read_notes(conn: &Connection, id: &str) -> rusqlite::Result<Vec<Note>> {
    conn.prepare_cached(
        "SELECT row_kind, local_id, revision, change, actor,
                               lease_created, lease_number, noted_at
                          FROM shared_changes WHERE global_id = ?1 ORDER BY sequence",
    )?
    .query_map([id], |r| {
        let created: Option<i64> = r.get(5)?;
        let number: Option<i64> = r.get(6)?;
        Ok(Note {
            kind: r.get(0)?,
            local_id: r.get(1)?,
            revision: r.get(2)?,
            change: r.get(3)?,
            actor: r.get(4)?,
            lease: created.zip(number).and_then(|(created, number)| {
                Some(Lease {
                    created: u64::try_from(created).ok()?,
                    number: u64::try_from(number).ok()?,
                })
            }),
            noted_at: r.get(7)?,
        })
    })?
    .collect()
}

pub(crate) fn take_notes(conn: &Connection, id: &str) -> rusqlite::Result<()> {
    conn.prepare_cached("DELETE FROM shared_changes WHERE global_id = ?1")?
        .execute([id])?;
    Ok(())
}

fn advance(rank: Rank, note: &Note, now: i64, entropy: Entropy) -> Option<Rank> {
    let noted_at = if note.noted_at == 0 {
        now
    } else {
        note.noted_at
    };
    let moved = note.change == "move";
    let change = match (note.change.as_str(), note.actor.as_deref(), note.lease) {
        ("delete", _, _) => Change::Delete,
        (_, Some("person"), _) => Change::Person,
        (_, Some("agent"), _) => Change::Agent,
        (_, Some("dreamer"), Some(lease)) if moved => Change::NightlyMove {
            at_move: rank.moves,
            lease,
        },
        (_, Some("dreamer"), Some(lease)) => Change::Nightly {
            at_move: rank.moves,
            lease,
        },
        _ => Change::Automatic,
    };
    let mut next = rank.advance(change, noted_at, entropy)?;
    if moved && !matches!(change, Change::NightlyMove { .. }) {
        next.moves = next.moves.checked_add(1)?;
        (next.lease_created, next.lease_number) = (0, 0);
    }
    Some(next)
}

pub(crate) fn advance_notes(
    mut rank: Rank,
    notes: &[Note],
    now: i64,
    mut entropy: impl FnMut() -> rusqlite::Result<Entropy>,
) -> rusqlite::Result<Rank> {
    let mut person = None;
    for note in notes {
        if rank == Rank::DELETED {
            break;
        }
        if note.actor.is_none() && person == Some(note.revision) && note.change != "delete" {
            if note.change == "move" {
                rank.moves = rank
                    .moves
                    .checked_add(1)
                    .ok_or(rusqlite::Error::InvalidQuery)?;
                (rank.lease_created, rank.lease_number) = (0, 0);
            }
            continue;
        }
        person = (note.actor.as_deref() == Some("person")).then_some(note.revision);
        rank = advance(rank, note, now, entropy()?).ok_or(rusqlite::Error::InvalidQuery)?;
    }
    Ok(rank)
}

pub(crate) fn has_notes(conn: &Connection) -> rusqlite::Result<bool> {
    conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM shared_changes)")?
        .query_row([], |r| r.get(0))
}

/// Settle up to `limit` distinct rows, leaving the rest available to the next
/// short transaction. Projects without an explicit fleet policy stay private.
pub fn settle(
    tx: &Transaction<'_>,
    now: i64,
    entropy: impl FnMut() -> rusqlite::Result<Entropy>,
    limit: usize,
) -> rusqlite::Result<usize> {
    Ok(settle_with_policy(tx, now, entropy, limit, None, &BatchBudget::start())?.rows)
}

pub(crate) fn settle_with_policy(
    tx: &Transaction<'_>,
    now: i64,
    mut entropy: impl FnMut() -> rusqlite::Result<Entropy>,
    limit: usize,
    fleet: Option<&ProjectEligibility>,
    budget: &BatchBudget,
) -> rusqlite::Result<Settled> {
    // Visit each row in the order of its first pending note. The inner seek
    // hits the row index, so a large backlog does not require a full sort.
    let ids = tx
        .prepare_cached(
            "SELECT n.global_id FROM shared_changes n
        WHERE n.sequence = (SELECT first.sequence FROM shared_changes first
            WHERE first.global_id = n.global_id ORDER BY first.sequence LIMIT 1)
        ORDER BY n.sequence LIMIT ?1",
        )?
        .query_map([limit.min(BATCH_ROWS) as i64], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if ids.is_empty() {
        return Ok(Settled::default());
    }
    let (_, mut counter) = records::state_and_change(tx)?;
    let original_counter = counter;
    let mut facts = BTreeSet::new();
    let mut processed = 0;
    for id in &ids {
        let notes = read_notes(tx, id)?;
        take_notes(tx, id)?;
        let last = notes.last().ok_or(rusqlite::Error::InvalidQuery)?;
        let before = records::mended_row(tx, id, &mut counter)?;
        let previous = before.winner();
        let held = match previous {
            Some(version) => is_undisplayed(tx, version)?,
            None => false,
        };
        if held
            && !notes
                .iter()
                .any(|note| note.actor.as_deref() == Some("person"))
        {
            // Whoever wrote these changes only saw the older text shown here.
            // A version built on it would replace the newer one everywhere,
            // so only the person may do that.
            log_dropped(id, last.actor.as_deref());
            processed += 1;
            if budget.full(processed) {
                break;
            }
            continue;
        }
        if last.kind == "memory" {
            if let Some(Content::Body { fields }) = previous.filter(|_| !held).map(Version::content)
            {
                facts.extend(Fact::from_body(fields));
            }
        }
        let rank = advance_notes(
            previous.map(Version::rank).unwrap_or_default(),
            &notes,
            now,
            &mut entropy,
        )?;
        if rank == Rank::DELETED {
            let mut row = before.clone();
            let done = matches!(
                crate::shared_store::change_over::stage(tx)?,
                crate::shared_store::change_over::Stage::Done(_)
            );
            let exported = match &before.shared {
                Some(version) => done || may_leave(tx, version, fleet),
                None => done && records::was_shared(tx, id)?,
            };
            row.local(Version::deleted(id.clone()), exported);
            counter = records::write_row(tx, id, &before, &mut row, counter)?;
            if done && last.change == "delete" {
                tx.prepare_cached(
                    "UPDATE replica_ids SET local_id = NULL, deleted_at = ?2 WHERE global_id = ?1",
                )?
                .execute(params![id, now])?;
            }
            if last.change != "delete" {
                tracing::warn!(
                    global_id = id,
                    "ck-mc: shared memories: dropping an edit under a deleted row id"
                );
                counter = reidentify(tx, last, id, counter, now, entropy()?, fleet)?;
            }
        } else if let Some(fields) = readable_body(
            tx,
            id,
            &last.kind,
            last.local_id,
            previous.filter(|_| !held),
        )? {
            if last.kind == "memory" {
                facts.extend(Fact::from_body(&fields));
            }
            let version = match previous {
                Some(old) => old.edit_body(rank, fields),
                None => Version::new(id.clone(), rank, Content::Body { fields }),
            }
            .ok_or(rusqlite::Error::InvalidQuery)?;
            let mut row = before.clone();
            let export = may_leave(tx, &version, fleet);
            row.local(version, export);
            counter = records::write_row(tx, id, &before, &mut row, counter)?;
        }
        if held {
            // The new local version describes what the writer actually saw,
            // not the unsupported content previously held under this id.
            clear_undisplayed(tx, id)?;
        }
        processed += 1;
        if budget.full(processed) {
            break;
        }
    }
    if counter != original_counter {
        records::save_change(tx, counter)?;
    }
    let mut changed = Vec::new();
    if !facts.is_empty() {
        tx.execute("INSERT INTO replica_applying(applying) VALUES (1)", [])?;
        for fact in facts {
            if settle_fact(tx, &fact, true)? {
                let change = fact.change();
                if !changed.contains(&change) {
                    changed.push(change);
                }
            }
        }
        tx.execute("DELETE FROM replica_applying", [])?;
    }
    Ok(Settled {
        rows: processed,
        changed,
    })
}

/// The body of a row, or none when the row itself is damaged. Its change is
/// dropped then: every other change would wait behind it for good, and
/// nothing could arrive either. The row keeps the version it has.
fn readable_body(
    tx: &Transaction<'_>,
    id: &str,
    kind: &str,
    local: i64,
    previous: Option<&Version>,
) -> rusqlite::Result<Option<Map<String, Value>>> {
    match build_body(tx, kind, local, previous) {
        Err(error) if records::unreadable(&error) => {
            if records::first_report("unreadable row", id) {
                tracing::warn!(
                    global_id = id,
                    "ck-mc: shared memories: a row here cannot be read; its changes are not shared"
                );
            }
            Ok(None)
        }
        body => body,
    }
}

/// Log a dropped change to a memory whose newest version this release can't
/// display, once per row and start. A nightly run would repeat it every night.
fn log_dropped(id: &str, actor: Option<&str>) {
    if records::first_report("dropped change", id) {
        tracing::warn!(
            global_id = id,
            actor = actor.unwrap_or("automatic"),
            "ck-mc: shared memories: dropped a change to a memory whose newest version this release cannot display"
        );
    }
}

fn reidentify(
    tx: &Transaction<'_>,
    note: &Note,
    old_id: &str,
    counter: u64,
    now: i64,
    entropy: Entropy,
    fleet: Option<&ProjectEligibility>,
) -> rusqlite::Result<u64> {
    let table = replica_writer::table(&note.kind);
    let sql = format!(
        "UPDATE {} SET global_id = 'r.' || lower(hex(randomblob(16)))
                     WHERE id = ?1 AND global_id = ?2 RETURNING global_id",
        table.name
    );
    let Some(id) = tx
        .prepare_cached(&sql)?
        .query_row(params![note.local_id, old_id], |r| r.get::<_, String>(0))
        .optional()?
    else {
        return Ok(counter);
    };
    tx.prepare_cached("UPDATE replica_ids SET local_id = NULL WHERE global_id = ?1")?
        .execute([old_id])?;
    tx.prepare_cached("INSERT INTO replica_ids(kind, global_id, local_id) VALUES (?1, ?2, ?3)")?
        .execute(params![note.kind, id, note.local_id])?;
    let Some(fields) = readable_body(tx, &id, &note.kind, note.local_id, None)? else {
        return Ok(counter);
    };
    let rank = Rank::default()
        .advance(Change::Automatic, now, entropy)
        .ok_or(rusqlite::Error::InvalidQuery)?;
    let version = Version::new(id.clone(), rank, Content::Body { fields })
        .ok_or(rusqlite::Error::InvalidQuery)?;
    let before = records::get_row(tx, &id)?;
    let mut row = before.clone();
    let export = may_leave(tx, &version, fleet);
    row.local(version, export);
    records::write_row(tx, &id, &before, &mut row, counter)
}
