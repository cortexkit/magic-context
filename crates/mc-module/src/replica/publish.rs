//! Sending the outbox.
//!
//! A round claims up to [`super::BATCH`] outbox rows in one transaction:
//! each row's message body ([`Body`]) is fixed then, its snapshot stored
//! with the row (`frozen`) unless a dreamer's change list fixed it already
//! ([`super::name_writer`]), and the row is marked `sending`. The bodies are
//! sealed in one vault call, and each sealed envelope is published with the
//! message id `<global id>@<revision>/<store id>`, the store id being the
//! one the row was first claimed under.
//! - An acknowledged publish marks the row `published` with the stream
//!   sequence it got. The row stays until the stream delivers the message
//!   back to this computer ([`super::apply`]): until then this computer's
//!   change is later in the stream than anything it receives for that row.
//! - A duplicate acknowledgement names this computer's own message: the
//!   same message id is only ever this store's same message. One at a
//!   sequence this computer has read already needs nothing more.
//! - The first unconfirmed publish ends the round: the hub may be taking
//!   the connection but not answering, and each publish would wait for its
//!   own timeout. Its row and the rest stay `sending`, and the next round
//!   sends each again, carrying the same message under the same id, so the
//!   hub stores it once.
//! - A change to a row meanwhile raises its revision once and is a new
//!   outbox row ([`super::schema`]): the message being sent stays as it was.
//! - One vault call seals at most [`super::seal::MAX_BATCH_BYTES`]. Claimed
//!   rows past that stay `sending` for the next round.
//! - An envelope over [`MAX_ENVELOPE_BYTES`] stays in the outbox as
//!   `too_large`, logged once; a row whose owner can't be named in a hub
//!   subject stays as `unaddressable`, logged once per owner. Either is
//!   tried again when the row changes. If this computer passed over another
//!   computer's change of the row for it, that change is applied now, as
//!   this one can't reach the others ([`super::apply`]).
//! - Each claimed row records the subject it is sent under with its global
//!   id. A tombstone goes to that subject, where the other computers hold
//!   the row, whatever owner the row had here when it was deleted; the
//!   tombstone of a row never sent anywhere is dropped, as no other
//!   computer holds the row. Rows that can't be sent wait in a state of
//!   their own, so no number of them keeps a claim from later changes.

use std::collections::HashSet;
use std::sync::{Mutex, PoisonError};

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{Map, Value};
use zeroize::Zeroizing;

use super::seal::{batch_len, SealInput};
use super::wire::{self, Body, Envelope, Writer, MAX_ENVELOPE_BYTES};
use super::{join_outbox, snapshot, table, Admission, Replica, RoundError, BATCH};

/// What one round of sending did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PublishReport {
    pub sent: usize,
    pub unconfirmed: usize,
    pub too_large: usize,
    pub unaddressable: usize,
}

/// One claimed outbox row, ready to seal.
struct Claimed {
    outbox_id: i64,
    kind: String,
    local_id: i64,
    subject: String,
    body: Body,
    project: Option<String>,
}

/// A claim can be retired or re-addressed while the vault is sealing it.
/// Look up all sealed message identities by outbox rowid in one read.
fn still_claimed(conn: &Connection, items: &[Claimed]) -> rusqlite::Result<HashSet<i64>> {
    let identities = items
        .iter()
        .map(|item| {
            (
                item.outbox_id,
                &item.body.global_id,
                item.body.revision,
                &item.body.writer.store_id,
            )
        })
        .collect::<Vec<_>>();
    let identities = serde_json::to_string(&identities).expect("message identities serialize");
    let mut statement = conn.prepare_cached(
        "SELECT o.id FROM json_each(?1) claimed
         CROSS JOIN replica_outbox o ON o.id = json_extract(claimed.value, '$[0]')
         WHERE o.state = 'sending' AND o.global_id = json_extract(claimed.value, '$[1]')
           AND o.revision = json_extract(claimed.value, '$[2]')
           AND o.sender = json_extract(claimed.value, '$[3]')",
    )?;
    let current = statement
        .query_map([identities], |row| row.get(0))?
        .collect();
    current
}

/// Whether `item`'s claim still stands, read right before its publish: its
/// outbox row is still there, still being sent with the same message
/// identity, and its project is not an old id of a join this computer
/// listed or has recorded since. A join can be applied while an earlier
/// record of the batch is being published, without any notice reaching
/// the gate, so the store is asked again for every record.
fn claim_stands(
    conn: &Connection,
    item: &Claimed,
    listed: &join_outbox::OldProjects,
) -> rusqlite::Result<bool> {
    let project: Option<Option<String>> = conn
        .prepare_cached(&format!(
            "SELECT {} FROM replica_outbox o
              WHERE o.id = ?1 AND o.state = 'sending' AND o.global_id = ?2
                AND o.revision = ?3 AND o.sender = ?4",
            join_outbox::fixed_project()
        ))?
        .query_row(
            params![
                item.outbox_id,
                item.body.global_id,
                item.body.revision,
                item.body.writer.store_id
            ],
            |row| row.get(0),
        )
        .optional()?;
    match project {
        None => Ok(false),
        Some(None) => Ok(true),
        Some(Some(project)) => Ok(!listed.with_recorded(conn)?.contains(&project)),
    }
}

#[cfg(test)]
thread_local! {
    /// Off only in a test that compares the sends with and without the
    /// per-record check.
    pub(super) static RECHECK_EACH_RECORD: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

fn recheck_each_record() -> bool {
    #[cfg(test)]
    return RECHECK_EACH_RECORD.with(std::cell::Cell::get);
    #[cfg(not(test))]
    true
}

#[cfg(test)]
#[test]
#[ignore = "synthetic sealed-batch validation timing"]
fn fleet_join_measure_sealed_claim_validation() {
    use crate::replica::test_support::{box_of, memory, Computer};
    let hub = crate::replica::hub::InMemoryHub::new();
    let a = Computer::new(&hub, 1);
    a.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i < 50000)
             INSERT INTO replica_outbox(kind, local_id, revision, base_revision, change, created_at, state, actor)
               SELECT 'memory', i, 1, 0, 'create', 1, 'published', 'ck-mc' FROM n",
        );
    for i in 0..BATCH {
        memory(&a, "pj-measured", &format!("Unsent memory {i}"));
    }
    let (items, _, _) =
        a.db.with_connection(|conn| claim(conn, &box_of(1), BATCH, &Default::default()))
            .unwrap();
    assert_eq!(items.len(), BATCH);
    let start = std::time::Instant::now();
    for _ in 0..100 {
        assert_eq!(
            a.db.with_connection(|conn| still_claimed(conn, &items))
                .unwrap()
                .len(),
            BATCH
        );
    }
    println!(
        "sealed claim validation: {:?} mean for {} identities and 50,000 unrelated rows",
        start.elapsed() / 100,
        items.len()
    );
}

/// Owners already logged as unaddressable by this process.
static UNADDRESSABLE_LOGGED: Mutex<Option<HashSet<String>>> = Mutex::new(None);

fn log_unaddressable(kind: &str, owner: &str, reason: &str) {
    let mut logged = UNADDRESSABLE_LOGGED
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if logged
        .get_or_insert_with(HashSet::new)
        .insert(format!("{kind}:{owner}"))
    {
        tracing::warn!(
            %kind,
            %owner,
            %reason,
            "ck-mc: replica: rows of this kind stay on this computer"
        );
    }
}

impl Replica {
    /// Send one batch of the outbox. Nothing is sent before this computer
    /// joined the stream, so its rows meet the facts others already
    /// published first, nor after a start before the engine read the stream
    /// to its end ([`Replica::catch_up`]).
    pub(super) async fn publish_admitted(
        &self,
        admission: &Admission<'_>,
    ) -> Result<PublishReport, RoundError> {
        let mut report = PublishReport::default();
        if self.joined_at()?.is_none() {
            return Ok(report);
        }
        self.catch_up(admission).await?;
        report.sent = self.publish_removals(admission).await?;
        admission.boundary().await?;
        let old_projects = admission.old_projects();
        let (rows, unaddressable, changes) = self
            .db
            .with_connection(|conn| claim(conn, &self.box_id, BATCH, &old_projects))
            .map_err(|error| format!("claiming the outbox: {error}"))?;
        for change in changes {
            self.db.changed(change);
        }
        report.unaddressable = unaddressable;
        let mut inputs = Vec::with_capacity(rows.len());
        let mut claimed = Vec::with_capacity(rows.len());
        for item in rows {
            let plaintext = Zeroizing::new(item.body.to_bytes());
            // The envelope holds at least the plaintext in base64. One that
            // can't fit takes no room in the vault call from the others.
            let least = plaintext.len().saturating_mul(4).div_ceil(3);
            if least > MAX_ENVELOPE_BYTES {
                self.set_aside(&item, least)?;
                report.too_large += 1;
                continue;
            }
            inputs.push(SealInput {
                aad: wire::aad(&item.body.global_id, item.body.revision, &item.subject),
                plaintext,
            });
            claimed.push(item);
        }
        // Rows past the call's size stay `sending`, as after an unconfirmed
        // publish, so the next round claims them first.
        let batch = batch_len(inputs.iter().map(|input| input.plaintext.len()));
        inputs.truncate(batch);
        claimed.truncate(batch);
        if claimed.is_empty() {
            return Ok(report);
        }
        let mut changed_projects = admission
            .checkpoint_changed()
            .await?
            .then(|| admission.old_projects());
        let sealed = self.sealer.seal_batch(&inputs).await;
        drop(inputs);
        let sealed = match sealed {
            Ok(sealed) => sealed,
            Err(error) => {
                admission.checkpoint().await?;
                return Err(format!("sealing: {error}").into());
            }
        };
        let current = self
            .db
            .with_connection(|conn| still_claimed(conn, &claimed))
            .map_err(|error| format!("rechecking the sealed outbox batch: {error}"))?;
        let mut failure = None;
        let mut listed = admission.old_projects();
        for (index, (item, sealed)) in claimed.iter().zip(sealed).enumerate() {
            // Unsent claims stay in `sending`, just as after an interrupted
            // publish, so the next round retries their frozen message ids.
            if admission.checkpoint_changed().await? {
                changed_projects = Some(admission.old_projects());
                listed = admission.old_projects();
            }
            // A join may have retired a snapshot while it was being sealed.
            if !current.contains(&item.outbox_id)
                || changed_projects
                    .as_ref()
                    .zip(item.project.as_deref())
                    .is_some_and(|(projects, id)| projects.contains(id))
            {
                continue;
            }
            // Or while an earlier record of this batch was being published:
            // ask the store again for this one. A record whose claim no
            // longer stands is skipped, not failed; the move queued its
            // replacement. The only send that can still finish after a join
            // lands is the publish already awaited below when it landed.
            let stands = !recheck_each_record()
                || self
                    .db
                    .with_connection(|conn| claim_stands(conn, item, &listed))
                    .map_err(|error| format!("rechecking an outbox claim: {error}"))?;
            if !stands {
                continue;
            }
            let envelope = Envelope {
                global_id: item.body.global_id.clone(),
                revision: item.body.revision,
                epoch: sealed.epoch,
                nonce: sealed.nonce,
                ciphertext: sealed.ciphertext,
            }
            .to_bytes();
            if envelope.len() > MAX_ENVELOPE_BYTES {
                self.set_aside(item, envelope.len())?;
                report.too_large += 1;
                continue;
            }
            let id = wire::message_id(
                &item.body.global_id,
                item.body.revision,
                &item.body.writer.store_id,
            );
            match self.hub.publish(&item.subject, &id, envelope).await {
                Ok(ack) => {
                    let position = self.position()?;
                    self.db
                        .with_connection(|conn| {
                            sent(
                                conn,
                                item.outbox_id,
                                ack.seq,
                                ack.duplicate && ack.seq <= position,
                            )
                        })
                        .map_err(|error| error.to_string())?;
                    report.sent += 1;
                }
                Err(error) => {
                    report.unconfirmed += claimed.len() - index;
                    failure = Some(error);
                    break;
                }
            }
        }
        match failure {
            Some(error) if report.sent == 0 => Err(format!("publishing: {error}").into()),
            _ => Ok(report),
        }
    }

    /// Leave `item`, whose sealed envelope is `bytes` long or longer, on this
    /// computer: the hub doesn't take a message of that size.
    fn set_aside(&self, item: &Claimed, bytes: usize) -> Result<(), RoundError> {
        tracing::warn!(
            global_id = %item.body.global_id,
            revision = %item.body.revision,
            bytes = %bytes,
            max_bytes = %MAX_ENVELOPE_BYTES,
            "ck-mc: replica: the sealed envelope is over the hub's size limit; it stays on this computer"
        );
        let changes = self
            .db
            .with_connection(|conn| unsendable(conn, item, "too_large"))
            .map_err(|error| error.to_string())?;
        for change in changes {
            self.db.changed(change);
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) async fn publish(&self) -> Result<PublishReport, String> {
        self.publish_admitted(&Admission::ungated())
            .await
            .map_err(RoundError::ungated)
    }
}

/// One outbox row as the claim reads it.
struct Waiting {
    outbox_id: i64,
    kind: String,
    local_id: i64,
    revision: i64,
    base: i64,
    change: String,
    global: Option<String>,
    level: Option<String>,
    owner: Option<String>,
    actor: String,
    epoch: Option<i64>,
    sender: Option<String>,
    frozen: Option<String>,
}

/// Claim up to `limit` rows to send: `pending` ones and `sending` ones a
/// round before could not confirm. Returns the claimed rows and how many
/// were found unaddressable.
fn claim(
    conn: &mut Connection,
    box_id: &str,
    limit: usize,
    old_projects: &join_outbox::OldProjects,
) -> rusqlite::Result<(Vec<Claimed>, usize, Vec<crate::app_read::Change>)> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut changes = Vec::new();
    // Read in the claim's own transaction: an apply may have given the
    // store a new one.
    let store_id = super::store_id(&tx)?;
    let columns = "o.id, o.kind, o.local_id, o.revision, o.base_revision, o.change, o.global_id,
                   o.level, o.owner, o.actor, o.epoch, o.sender, o.frozen";
    let mut statement;
    let limit = limit as i64;
    let mut bindings: Vec<&dyn rusqlite::ToSql> = vec![&limit];
    let old = old_projects.json();
    if let Some(ref old) = old {
        // Exclude late writes before LIMIT so they cannot starve the rest
        // of the queue. Resolve current owners in the claim's one SQL read.
        statement = tx.prepare_cached(&format!(
            "WITH old(id) AS (SELECT value FROM json_each(?2))
             SELECT {columns} FROM replica_outbox o
               LEFT JOIN memories m ON o.kind = 'memory' AND m.id = o.local_id AND m.level = 'project'
               LEFT JOIN primers p ON o.kind = 'primer' AND p.id = o.local_id
               LEFT JOIN memory_observations a ON o.kind = 'observation' AND a.id = o.local_id
              WHERE o.state IN ('pending', 'sending')
                AND COALESCE(m.owner_id, '') NOT IN (SELECT id FROM old)
                AND COALESCE(p.project_path, '') NOT IN (SELECT id FROM old)
                AND COALESCE(a.project_id, '') NOT IN (SELECT id FROM old)
                AND COALESCE({}, '') NOT IN (SELECT id FROM old)
              ORDER BY o.id LIMIT ?1", join_outbox::fixed_project(),
        ))?;
        bindings.push(old);
    } else {
        statement = tx.prepare_cached(&format!(
            "SELECT {columns} FROM replica_outbox o WHERE o.state IN ('pending', 'sending') ORDER BY o.id LIMIT ?1",
        ))?;
    }
    let rows: Vec<Waiting> = statement
        .query_map(bindings.as_slice(), |row| {
            Ok(Waiting {
                outbox_id: row.get(0)?,
                kind: row.get(1)?,
                local_id: row.get(2)?,
                revision: row.get(3)?,
                base: row.get(4)?,
                change: row.get(5)?,
                global: row.get(6)?,
                level: row.get(7)?,
                owner: row.get(8)?,
                actor: row.get(9)?,
                epoch: row.get(10)?,
                sender: row.get(11)?,
                frozen: row.get(12)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    drop(statement);
    let mut claimed = Vec::new();
    let mut unaddressable = 0;
    for row in rows {
        let outbox_id = row.outbox_id;
        let fixed = match &row.frozen {
            Some(frozen) => {
                let Some(global) = row.global.clone() else {
                    tx.execute("DELETE FROM replica_outbox WHERE id = ?1", [outbox_id])?;
                    continue;
                };
                if row.change == "delete" && !sent_somewhere(&tx, &global)? {
                    changes.extend(discard_unsent_delete(
                        &tx,
                        outbox_id,
                        &row.kind,
                        row.local_id,
                    )?);
                    continue;
                }
                Some(Frozen {
                    global_id: global,
                    revision: row.revision,
                    level: row.level.clone(),
                    owner: row.owner.clone().unwrap_or_default(),
                    snapshot: serde_json::from_str::<Option<Map<String, Value>>>(frozen)
                        .ok()
                        .flatten(),
                })
            }
            None => None,
        };
        let fixed = match fixed {
            Some(fixed) => fixed,
            None => {
                let Some(current) = current(&tx, &row.kind, row.local_id)? else {
                    // The row is gone without a delete to send.
                    tx.execute("DELETE FROM replica_outbox WHERE id = ?1", [outbox_id])?;
                    continue;
                };
                // Check the subject before anything is fixed: an owner the
                // hub can't name keeps the row waiting, read afresh when it
                // changes.
                if let Err(reason) =
                    wire::subject(&row.kind, current.level.as_deref(), &current.owner)
                {
                    log_unaddressable(&row.kind, &current.owner, &reason);
                    tx.execute(
                        "UPDATE replica_outbox SET revision = ?2 WHERE id = ?1",
                        params![outbox_id, current.revision],
                    )?;
                    changes.extend(set_unsendable(
                        &tx,
                        outbox_id,
                        &row.kind,
                        row.local_id,
                        "unaddressable",
                        box_id,
                    )?);
                    unaddressable += 1;
                    continue;
                }
                match fix(&tx, outbox_id, &row.kind, row.local_id, &store_id, true)? {
                    Some(fixed) => fixed,
                    None => {
                        tx.execute("DELETE FROM replica_outbox WHERE id = ?1", [outbox_id])?;
                        continue;
                    }
                }
            }
        };
        let subject = match wire::subject(&row.kind, fixed.level.as_deref(), &fixed.owner) {
            Ok(subject) => subject,
            Err(reason) if row.change == "delete" => {
                // A tombstone goes to the subject its row was last sent
                // under, so this is never expected; it waits out of every
                // claim's way all the same.
                log_unaddressable(&row.kind, &fixed.owner, &reason);
                tx.execute(
                    "UPDATE replica_outbox SET state = 'unaddressable' WHERE id = ?1",
                    [outbox_id],
                )?;
                unaddressable += 1;
                continue;
            }
            Err(reason) => {
                log_unaddressable(&row.kind, &fixed.owner, &reason);
                changes.extend(set_unsendable(
                    &tx,
                    outbox_id,
                    &row.kind,
                    row.local_id,
                    "unaddressable",
                    box_id,
                )?);
                unaddressable += 1;
                continue;
            }
        };
        let sender = row.sender.clone().unwrap_or_else(|| store_id.clone());
        tx.execute(
            "UPDATE replica_outbox SET state = 'sending', sender = ?2 WHERE id = ?1",
            params![outbox_id, sender],
        )?;
        if row.change != "delete" {
            // The row may be in the stream under this subject from now on,
            // so its tombstone goes there.
            tx.execute(
                "UPDATE replica_ids SET subject = ?2, level = ?3, owner = ?4 WHERE global_id = ?1",
                params![fixed.global_id, subject, fixed.level, fixed.owner],
            )?;
        }
        claimed.push(Claimed {
            outbox_id,
            kind: row.kind.clone(),
            local_id: row.local_id,
            subject,
            project: match row.kind.as_str() {
                "memory" if fixed.level.as_deref() == Some("project") => Some(fixed.owner),
                "primer" => Some(fixed.owner),
                "observation" => fixed
                    .snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.get("project_id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                _ => None,
            },
            body: Body {
                kind: row.kind,
                global_id: fixed.global_id,
                revision: fixed.revision,
                base_revision: row.base,
                change: row.change,
                writer: Writer {
                    box_id: box_id.to_owned(),
                    store_id: sender,
                    actor: row.actor,
                    dreamer_epoch: row.epoch,
                },
                snapshot: fixed.snapshot,
            },
        });
    }
    tx.commit()?;
    Ok((claimed, unaddressable, changes))
}

/// No other computer holds this row, so no tombstone will come back to
/// decide the facts it held here. Reconcile them as we discard the delete.
pub(super) fn discard_unsent_delete(
    tx: &Connection,
    outbox: i64,
    kind: &str,
    local: i64,
) -> rusqlite::Result<Vec<crate::app_read::Change>> {
    tx.execute("DELETE FROM replica_outbox WHERE id = ?1", [outbox])?;
    if kind == super::schema::MEMORIES.kind {
        super::apply::unsent_survivor_gone(tx, local)
    } else {
        Ok(Vec::new())
    }
}

/// Whether row `global` was ever sent to the stream, by this computer or
/// another: a subject is recorded for it ([`super::schema`]).
fn sent_somewhere(tx: &Connection, global: &str) -> rusqlite::Result<bool> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM replica_ids WHERE global_id = ?1 AND subject IS NOT NULL)",
        [global],
        |row| row.get(0),
    )
}

/// A message's fixed content: the row's global id and revision, the level
/// and owner its subject names, and its snapshot (none for a delete).
struct Frozen {
    global_id: String,
    revision: i64,
    level: Option<String>,
    owner: String,
    snapshot: Option<Map<String, Value>>,
}

/// Fix outbox row `outbox_id`'s message to row `local_id` of `kind` as it
/// stands now, storing its snapshot with the outbox row, its revision, and
/// the global id, level and owner it is sent under. A row never sent gets
/// its global id now when `assign`; otherwise it is left as it is and
/// `None` returned, as it is when the row is gone.
fn fix(
    tx: &Connection,
    outbox_id: i64,
    kind: &str,
    local_id: i64,
    store_id: &str,
    assign: bool,
) -> rusqlite::Result<Option<Frozen>> {
    let Some(current) = current(tx, kind, local_id)? else {
        return Ok(None);
    };
    let global = match current.global_id {
        Some(global) => global,
        None if assign => {
            let global = wire::global_id(store_id, kind, local_id);
            snapshot::assign(tx, kind, local_id, &global)?;
            global
        }
        None => return Ok(None),
    };
    let snapshot = snapshot::read(tx, kind, store_id, local_id)?;
    tx.execute(
        "UPDATE replica_outbox SET frozen = ?2, revision = ?3, global_id = ?4, level = ?5, owner = ?6
          WHERE id = ?1",
        params![
            outbox_id,
            serde_json::to_string(&snapshot).expect("a snapshot serializes"),
            current.revision,
            global,
            current.level,
            current.owner
        ],
    )?;
    Ok(Some(Frozen {
        global_id: global,
        revision: current.revision,
        level: current.level,
        owner: current.owner,
        snapshot,
    }))
}

/// Freeze outbox row `outbox_id`, a change of row `local_id` of `kind`
/// that was sent once before, as the row stands now
/// ([`super::name_writer`]). From here on it carries this snapshot, and a
/// further change of the row is an outbox row of its own.
pub(crate) fn freeze(
    tx: &Connection,
    outbox_id: i64,
    kind: &str,
    local_id: i64,
    store_id: &str,
) -> rusqlite::Result<()> {
    fix(tx, outbox_id, kind, local_id, store_id, false)?;
    Ok(())
}

/// Queue row `local_id` of `kind`, sent before, to be sent to a stream
/// made anew at `revision`, as the row stands now ([`super::same_stream`]).
/// Its message is fixed as it is queued, at that revision, so it is not
/// sent at the row's own revision as an unfixed change would be, and a
/// further change of the row is an outbox row of its own. Its sender is
/// fixed when it is first claimed, as for any change. Returns whether it
/// was queued: a row gone or never sent is not.
pub(crate) fn queue_again(
    tx: &Connection,
    kind: &str,
    local_id: i64,
    revision: i64,
    store_id: &str,
) -> rusqlite::Result<bool> {
    let Some(Current {
        global_id: Some(global),
        level,
        owner,
        ..
    }) = current(tx, kind, local_id)?
    else {
        return Ok(false);
    };
    let snapshot = snapshot::read(tx, kind, store_id, local_id)?;
    tx.execute(
        "INSERT INTO replica_outbox
             (kind, local_id, revision, base_revision, change, created_at, actor,
              global_id, level, owner, frozen)
         VALUES (?1, ?2, ?3, 0, 'create', ?4, 'ck-mc', ?5, ?6, ?7, ?8)",
        params![
            kind,
            local_id,
            revision,
            crate::memory_writes::now_ms(),
            global,
            level,
            owner,
            serde_json::to_string(&snapshot).expect("a snapshot serializes")
        ],
    )?;
    Ok(true)
}

/// A frozen snapshot may predate a join even though its current row is
/// already canonical. Capture that row without reusing the old message id.
pub(super) fn requeue_join(
    tx: &Connection,
    stale: i64,
    kind: &str,
    local: i64,
    old: &str,
) -> rusqlite::Result<()> {
    let Some(row) = current(tx, kind, local)? else {
        return Ok(());
    };
    let pending = tx
        .prepare_cached(&format!(
            "SELECT EXISTS(SELECT 1 FROM replica_outbox o WHERE kind = ?1 AND local_id = ?2
           AND state = 'pending' AND id <> ?3 AND revision >= ?4 AND ({}) IS NOT ?5)",
            join_outbox::fixed_project(),
        ))?
        .query_row(params![kind, local, stale, row.revision, old], |row| {
            row.get::<_, bool>(0)
        })?;
    if pending {
        return Ok(());
    }
    let revision: i64 = tx.prepare_cached(
        "SELECT MAX(?3, COALESCE(MAX(revision), 0)) + 1 FROM replica_outbox WHERE kind = ?1 AND local_id = ?2",
    )?.query_row(params![kind, local, row.revision], |row| row.get(0))?;
    tx.execute("INSERT INTO replica_applying (applying) VALUES (1)", [])?;
    super::raise_to(tx, table(kind), local, revision)?;
    tx.execute("DELETE FROM replica_applying", [])?;
    queue_again(tx, kind, local, revision, &super::store_id(tx)?)?;
    Ok(())
}

/// A row's global id, revision, and the level and owner its subject names.
struct Current {
    global_id: Option<String>,
    revision: i64,
    level: Option<String>,
    owner: String,
}

fn current(conn: &Connection, kind: &str, id: i64) -> rusqlite::Result<Option<Current>> {
    let (level, owner) = match kind {
        "memory" => ("level", "owner_id"),
        "primer" => ("NULL", "project_path"),
        _ => ("NULL", "'all'"),
    };
    conn.query_row(
        &format!(
            "SELECT global_id, revision, {level}, {owner} FROM {} WHERE id = ?1",
            table(kind).name
        ),
        [id],
        |row| {
            Ok(Current {
                global_id: row.get(0)?,
                revision: row.get(1)?,
                level: row.get(2)?,
                owner: row.get(3)?,
            })
        },
    )
    .optional()
}

/// A claimed row's message can't be sent: it is over the size the hub
/// takes. The row waits as `state` ([`set_unsendable`]).
fn unsendable(
    conn: &mut Connection,
    item: &Claimed,
    state: &str,
) -> rusqlite::Result<Vec<crate::app_read::Change>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let changes = set_unsendable(
        &tx,
        item.outbox_id,
        &item.kind,
        item.local_id,
        state,
        &item.body.writer.box_id,
    )?;
    tx.commit()?;
    Ok(changes)
}

/// Outbox row `outbox_id`, a change of row `local_id` of `kind`, can't be
/// sent (`state` says why). It waits for the next change of its row, read
/// afresh then, unless a later change of the row waits already, which
/// replaces it. If this computer passed over another computer's change of
/// the row for one of its own that can't be sent, that change applies now
/// ([`super::apply::reconcile_after_send`]); the changes it makes are
/// returned, to be reported.
fn set_unsendable(
    tx: &Connection,
    outbox_id: i64,
    kind: &str,
    local_id: i64,
    state: &str,
    box_id: &str,
) -> rusqlite::Result<Vec<crate::app_read::Change>> {
    let later: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM replica_outbox
                        WHERE kind = ?1 AND local_id = ?2 AND id <> ?3
                          AND state <> 'published' AND frozen IS NULL)",
        params![kind, local_id, outbox_id],
        |row| row.get(0),
    )?;
    if later {
        tx.execute(
            "DELETE FROM replica_outbox WHERE id = ?1 AND change <> 'delete'",
            [outbox_id],
        )?;
    } else {
        tx.execute(
            "UPDATE replica_outbox SET state = ?2, frozen = NULL WHERE id = ?1 AND change <> 'delete'",
            params![outbox_id, state],
        )?;
    }
    super::apply::reconcile_after_send(tx, box_id, kind, local_id)
}

/// The stream acknowledged a claimed row at `seq`. `passed` is a duplicate
/// at a sequence this computer has read already: a message id is only ever
/// this store's own same message, so it is in the stream and was applied
/// or settled when it was read, and the row needs nothing more.
fn sent(conn: &mut Connection, outbox_id: i64, seq: u64, passed: bool) -> rusqlite::Result<()> {
    if passed {
        conn.execute(
            "DELETE FROM replica_outbox WHERE id = ?1 AND state = 'sending'",
            [outbox_id],
        )?;
        return Ok(());
    }
    conn.execute(
        "UPDATE replica_outbox SET state = 'published', stream_seq = ?2
          WHERE id = ?1 AND state = 'sending'",
        params![outbox_id, seq as i64],
    )?;
    // A change of a row deleted here while it was being sent keeps no copy
    // of the row once the send settles: the row's tombstone follows it, and
    // nothing reads a sent change of a row that no longer exists.
    conn.execute(
        "UPDATE replica_outbox SET frozen = 'null'
          WHERE id = ?1 AND state = 'published' AND change <> 'delete'
            AND frozen IS NOT NULL AND frozen <> 'null'
            AND EXISTS (SELECT 1 FROM replica_ids r
                         WHERE r.global_id = replica_outbox.global_id AND r.deleted_at IS NOT NULL)",
        [outbox_id],
    )?;
    Ok(())
}

/// Settle outbox row `outbox_id` as sent at `seq`, for tests.
#[cfg(test)]
pub(crate) fn settle_sent_for_tests(conn: &mut Connection, outbox_id: i64, seq: u64) {
    sent(conn, outbox_id, seq, false).unwrap();
}
