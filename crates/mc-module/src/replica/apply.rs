//! Following the stream: opening each message and applying it.
//!
//! Messages apply in stream order, each in its own transaction that also
//! stores the message's stream sequence, so a restart resumes after the
//! last applied one. The transaction first puts the row of
//! `replica_applying` in place, which keeps every capture trigger quiet:
//! an applied arrival is never sent again ([`super::schema`]).
//!
//! - A message that can't be opened, decoded or validated is recorded in
//!   `replica_rejects` with its sequence and reason, and skipped: one bad
//!   message never stops the stream. A message that fails for this
//!   computer's own reasons (the store busy or full, the vault unable to
//!   open it for now, as under an epoch this computer's vault doesn't hold
//!   yet, [`super::epochs`]) is never skipped: the round ends before it,
//!   and it is read again on a later one.
//! - A message that opens but that this build can't read was sent by a
//!   newer build: it holds a kind, a value or a field this one doesn't know.
//!   Its record is marked with the build that couldn't read it ([`unread`])
//!   and kept, and another build reads the message again by its sequence
//!   when it starts ([`Replica::reread`]).
//! - This computer's own messages come back too. One its outbox still
//!   waits for (the same global id, revision and sending store id) settles
//!   that outbox row. One sent under this store's id that the outbox
//!   doesn't know was sent by a copy of this store, or an earlier or later
//!   state of it (a store restored from a copy); the store takes a new id,
//!   so no id that copy may have sent is sent again for another row, and
//!   the message applies like anyone else's.
//! - The stream's order decides a row's state, the same on every computer:
//!   of the messages for one global id, the one with the highest revision,
//!   and of equal revisions the later one in the stream, is the row
//!   (`replica_ids.revision`, `seq`). An arrival that is the row's new
//!   winner replaces its replicated fields; replaced text goes to
//!   `memory_history`, where the dreamer's curate task, which tidies an
//!   owner's memories, sees it. One that isn't changes nothing.
//! - A change of this computer's own not yet back from the stream may win
//!   over an arrival: it does when its revision is at least the arrival's,
//!   since it lands later, unless it is a dreamer change the stream fences.
//!   The arrival is then passed over and kept (`replica_passed`), as it is
//!   what every other computer holds meanwhile. When the own change can no
//!   longer win, the row is brought to what every other computer holds
//!   ([`reconcile`]). An arrival that beats every own change applies, and
//!   the own changes still waiting to be sent go: their text stays in the
//!   history.
//! - One global id names one row. When two live memories hold one fact (the
//!   same level, owner, category and normalized text, the store's unique
//!   key), the one with the lower global id stays live and the other is
//!   archived, superseded by it. Every computer derives this from the ids
//!   alone, so it is written under the apply marker and never sent
//!   (`replica_derived`), and decided again whenever either row changes. A
//!   row never sent yet loses to any sent one until it is sent.
//! - Links map through `replica_ids`. A link to a global id not seen yet
//!   waits in `replica_pending_links` and is made when the id arrives.
//! - A delete removes the row the way the person's delete does, and marks
//!   its global id deleted, whatever this computer's own changes of it:
//!   deletes are final everywhere. Any later message for a deleted id is
//!   skipped.
//! - A dreamer change is fenced by the row it changes: it is recorded and
//!   skipped when the stream already holds a change of that row, for the
//!   same role, under a newer lease generation ([`fenced`]). Its computer had
//!   lost the role. The fence is read from the stream alone, so every
//!   computer decides the same for each message.
//! - An applied change is reported like a local write of its kind
//!   ([`ContextDb::changed`]), so the apps reload and the memory-changed
//!   wake goes out, and heads show it as an ordinary memory delta. It never
//!   changes `project_memory_epoch`.

use rusqlite::types::Value as Sql;
use rusqlite::{
    params, params_from_iter, Connection, OptionalExtension, Transaction, TransactionBehavior,
};
use serde_json::{json, Map, Value};

use super::epochs::{unopened, EpochStatus, Unopened, INVALID_PARAMS};
use super::hub::HubMessage;
use super::schema::{Table, MEMORIES, OBSERVATIONS};
use super::seal::{OpenInput, Opened};
use super::snapshot::{merged_metadata, to_sql, LINK_COLUMNS};
use super::wire::{self, Body, Envelope};
use super::{table, Admission, Replica, RoundError, BATCH};
use crate::app_read::Change;
use crate::memory_writes::now_ms;
use std::sync::atomic::Ordering;

/// What opening one message gave.
enum Opening {
    /// Its body.
    Body(Body),
    Removal(super::removal::Tombstone),
    /// It can never be applied, for this reason: recorded and skipped.
    Skip(Rejection),
    /// It may open later: the round ends before it. `missing` is the fleet
    /// epoch this computer's vault doesn't hold, when that is why.
    Hold {
        why: String,
        alert: bool,
        missing: Option<u64>,
    },
}

struct Rejection {
    reason: String,
    global_id: Option<String>,
}

/// The records of messages some build couldn't read, by their reason
/// ([`unread`]).
pub(super) const UNREAD_GLOB: &str = "unread by ck-mc *: *";

/// The records of messages to read again: those some build couldn't read
/// ([`unread`]), and those of builds from before the mark, which recorded the
/// bare reason. The bare ones are the reasons [`decode`], the envelope and a
/// removal give for a kind, a value or a field a build doesn't know. This
/// build still records one of them for a message that isn't a JSON object;
/// such a message is read once more at each start until its record ages out.
pub(super) const UNREAD: &str = "(reason GLOB 'unread by ck-mc *: *'
    OR reason GLOB 'unknown kind *'
    OR reason GLOB 'a * body on a * subject'
    OR reason GLOB 'the snapshot*'
    OR reason IN ('not a sealed envelope', 'not a message body', 'no snapshot',
                  'invalid project removal tombstone',
                  'inconsistent project removal tombstone'))";

/// `reason`, marked with the build that couldn't read the message. The mark
/// is part of the text, because a record holds nothing else that could tell
/// a later build to read the message again.
pub(super) fn unread(reason: &str) -> String {
    format!("unread by {}: {reason}", crate::version_line())
}

fn json_object(bytes: &[u8]) -> bool {
    serde_json::from_slice::<Map<String, Value>>(bytes).is_ok()
}

impl Replica {
    /// Read and apply the next messages after this computer's position.
    /// Returns how many were read. A round that can't apply a message for
    /// this computer's own reasons stops before it, with the position
    /// after the last message applied, to read it again. Rows to read again
    /// from the stream ([`reconcile`]) are read first. A read that starts a
    /// new consumer on the hub first checks that the stored position still
    /// belongs to the stream ([`Replica::check_stream`]): a hub that lost
    /// its storage and made the stream again only ends the consumer, and
    /// the engine may run on for long after.
    pub(super) async fn follow_admitted(
        &self,
        admission: &Admission<'_>,
    ) -> Result<usize, RoundError> {
        admission.boundary().await?;
        if self.hub.starts_consumer(self.position()?).await {
            self.check_stream(admission).await?;
        }
        if self.restore(admission).await? {
            admission.boundary().await?;
        } else {
            admission.checkpoint().await?;
        }
        let reread = self.reread(admission).await?;
        let after = self.position()?;
        let messages = self
            .hub
            .fetch(after, BATCH)
            .await
            .map_err(|error| format!("reading the stream: {error}"))?;
        if messages.is_empty() {
            return Ok(reread);
        }
        for batch in batches(&messages) {
            self.apply_batch(admission, batch).await?;
        }
        Ok(messages.len())
    }

    /// Open `messages` in one vault call and apply each, in order.
    async fn apply_batch(
        &self,
        admission: &Admission<'_>,
        messages: &[HubMessage],
    ) -> Result<(), RoundError> {
        let (openings, mut auth_failure) = self.open(admission, messages).await?;
        for (message, opening) in messages.iter().zip(openings) {
            if auth_failure && matches!(opening, Opening::Skip(_)) {
                // Wrong fleet keys also look like an authentication failure.
                // Recheck even without a marker before the first permanent skip.
                admission.boundary().await?;
                auth_failure = false;
            } else {
                admission.checkpoint().await?;
            }
            let body = match opening {
                Opening::Body(body) => Ok(Incoming::Row(body)),
                Opening::Removal(body) => {
                    let reviewed_writer = self.reviewed_writer(admission, &body).await?;
                    Ok(Incoming::Removal(body, reviewed_writer))
                }
                Opening::Skip(rejection) => Err(rejection),
                Opening::Hold {
                    why,
                    alert,
                    missing,
                } => {
                    return Err(self
                        .hold(&format!("opening {}: {why}", message.seq), alert, missing)
                        .into())
                }
            };
            let changes = self
                .db
                .with_connection(|conn| apply_message(conn, &self.box_id, message, body))
                .map_err(|error| format!("applying {}: {error}", message.seq))?;
            self.release();
            for change in changes {
                self.db.changed(change);
            }
            if let Err(error) = self.hub.ack(message.seq).await {
                tracing::debug!(
                    seq = %message.seq,
                    %error,
                    "ck-mc: replica: acknowledging a stream message failed"
                );
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) async fn follow(&self) -> Result<usize, String> {
        self.follow_admitted(&Admission::ungated())
            .await
            .map_err(RoundError::ungated)
    }

    /// Whether the row `removal` names is here only as the removed copy
    /// itself: this computer is not in the removal's list, but the row holds
    /// the reviewed content, and the message that decided it came from a
    /// computer that is. A computer added after a removal reads the removed
    /// row from the stream's history and then the removal, whose list can't
    /// name it. The row doesn't record its writer, so its deciding message
    /// is read again. One that is gone from the hub or no longer opens
    /// leaves the writer unknown, and the row is kept; a hub or vault that
    /// doesn't answer ends the round, since a kept row is sent to every
    /// computer again.
    async fn reviewed_writer(
        &self,
        admission: &Admission<'_>,
        removal: &super::removal::Tombstone,
    ) -> Result<bool, RoundError> {
        if removal.shared_with.contains(&self.box_id) {
            return Ok(false);
        }
        let deciding = self
            .db
            .with_connection(|conn| -> rusqlite::Result<Option<u64>> {
                let Some(found) = known(conn, &removal.global_id)? else {
                    return Ok(None);
                };
                let (Some(local), Some(seq)) = (found.local, found.seq) else {
                    return Ok(None);
                };
                let current = super::removal::settled_digest(
                    conn,
                    &removal.row_kind,
                    local,
                    &removal.global_id,
                )?;
                Ok((current.as_deref() == Some(removal.digest.as_str())).then_some(seq as u64))
            })
            .map_err(|error| error.to_string())?;
        let Some(seq) = deciding else {
            return Ok(false);
        };
        admission.checkpoint().await?;
        let message = self
            .hub
            .get(seq)
            .await
            .map_err(|error| format!("reading message {seq} again: {error}"))?;
        let Some(message) = message else {
            return Ok(false);
        };
        let (openings, auth_failure) = self.open(admission, std::slice::from_ref(&message)).await?;
        if auth_failure {
            // A message that fails to open may only mean that this computer
            // now holds another fleet's keys. Check that before the row is
            // kept, which can't be taken back.
            admission.boundary().await?;
        }
        Ok(matches!(
            openings.first(),
            Some(Opening::Body(body))
                if body.global_id == removal.global_id
                    && removal.shared_with.contains(&body.writer.box_id)
        ))
    }

    /// Hold the stream at a message that may open later: log `why` once,
    /// at error level when `alert`, and return it as the round's error. The
    /// replica task reads it again after its backoff, or at once when the
    /// epoch record changes ([`super::live`]). A hold for a fleet epoch
    /// this computer's vault doesn't hold (`missing`) stops every send
    /// until the vault gets the key, so it is recorded in the store, with
    /// the epoch and since when ([`super::hold_status`]), and logged at
    /// error level once per epoch, across restarts of the engine too.
    fn hold(&self, why: &str, alert: bool, missing: Option<u64>) -> String {
        if let Some(epoch) = missing {
            match self
                .db
                .with_connection(|conn| super::record_hold(conn, epoch, why))
            {
                Ok(first) => {
                    if first {
                        tracing::error!(
                            %epoch,
                            reason = %why,
                            "ck-mc: replica: the memory stream is held for a fleet epoch whose key this computer's vault doesn't hold; nothing is sent until it does"
                        );
                    }
                    return why.to_owned();
                }
                Err(error) => tracing::debug!(
                    %epoch,
                    %error,
                    "ck-mc: replica: recording the hold for a fleet epoch failed"
                ),
            }
        }
        let mut held = self
            .held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if held.as_deref() != Some(why) {
            if alert {
                tracing::error!(reason = %why, "ck-mc: replica: the memory stream is held");
            } else {
                tracing::info!(reason = %why, "ck-mc: replica: the memory stream is held");
            }
            *held = Some(why.to_owned());
        }
        why.to_owned()
    }

    /// A message applied: a later hold is logged again.
    fn release(&self) {
        self.held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }

    /// Open `messages` in one vault call, and say for each what it gave.
    /// A refused call holds the stream.
    async fn open(
        &self,
        admission: &Admission<'_>,
        messages: &[HubMessage],
    ) -> Result<(Vec<Opening>, bool), RoundError> {
        let envelopes: Vec<Result<Envelope, String>> = messages
            .iter()
            .map(|message| {
                serde_json::from_slice::<Envelope>(&message.payload).map_err(|_| {
                    let reason = "not a sealed envelope";
                    if json_object(&message.payload) {
                        unread(reason)
                    } else {
                        reason.to_owned()
                    }
                })
            })
            .collect();
        let inputs: Vec<OpenInput> = messages
            .iter()
            .zip(&envelopes)
            .filter_map(|(message, envelope)| {
                let envelope = envelope.as_ref().ok()?;
                Some(OpenInput {
                    epoch: envelope.epoch,
                    nonce: envelope.nonce.clone(),
                    ciphertext: envelope.ciphertext.clone(),
                    aad: wire::aad(&envelope.global_id, envelope.revision, &message.subject),
                })
            })
            .collect();
        let opened = if inputs.is_empty() {
            Vec::new()
        } else {
            admission.checkpoint().await?;
            match self.sealer.open_batch(&inputs).await {
                Ok(opened) => opened,
                Err(error) => {
                    admission.checkpoint().await?;
                    return Err(self
                        .hold(
                            &format!("opening: the vault refused the call: {error}"),
                            error.code == INVALID_PARAMS,
                            None,
                        )
                        .into());
                }
            }
        };
        let auth_failure = opened.iter().any(|item| matches!(item, Opened::Refused { code, .. } if code == super::epochs::OPEN_FAILED));
        let mut opened = opened.into_iter();
        let mut status: Option<EpochStatus> = None;
        let mut openings = Vec::with_capacity(messages.len());
        for (message, envelope) in messages.iter().zip(envelopes) {
            let envelope = match envelope {
                Err(reason) => {
                    openings.push(Opening::Skip(Rejection {
                        reason,
                        global_id: None,
                    }));
                    continue;
                }
                Ok(envelope) => envelope,
            };
            let skip = |reason| {
                Opening::Skip(Rejection {
                    reason,
                    global_id: Some(envelope.global_id.clone()),
                })
            };
            openings.push(match opened.next() {
                Some(Opened::Plaintext(bytes)) => {
                    // Only the person's own computers can seal a message, so
                    // one that opens to an object came from a build that
                    // could read it.
                    let skip = |reason: String| {
                        skip(if json_object(&bytes) {
                            unread(&reason)
                        } else {
                            reason
                        })
                    };
                    match decode(&bytes, &envelope, &message.subject) {
                        Ok(body) => Opening::Body(body),
                        Err(reason)
                            if reason == format!("unknown kind {}", super::removal::KIND) =>
                        {
                            match super::removal::Tombstone::decode(
                                &bytes,
                                &envelope,
                                &message.subject,
                            ) {
                                Ok(body) => Opening::Removal(body),
                                Err(reason) => skip(reason),
                            }
                        }
                        Err(reason) => skip(reason),
                    }
                }
                Some(Opened::Refused { code, .. }) if code == super::seal::ENVELOPE_INVALID => {
                    // Decided here without the vault: the envelope holds
                    // nothing the vault ever sealed.
                    skip(format!("not opened: {code}"))
                }
                Some(Opened::Refused { code, class }) => {
                    let status = match status {
                        Some(status) => status,
                        None => *status.insert(self.epochs.status().await),
                    };
                    match unopened(&code, &class, envelope.epoch, status) {
                        Unopened::Skip(reason) => skip(reason),
                        Unopened::Hold {
                            why,
                            alert,
                            missing,
                        } => Opening::Hold {
                            why,
                            alert,
                            missing,
                        },
                    }
                }
                None => Opening::Hold {
                    why: "the vault gave no answer for it".into(),
                    alert: false,
                    missing: None,
                },
            });
        }
        Ok((openings, auth_failure))
    }

    /// Read again, by sequence, each message queued to be read again
    /// ([`reconcile`]), and apply it if it still decides its row.
    async fn restore(&self, admission: &Admission<'_>) -> Result<bool, RoundError> {
        let (queued, restore_held): (Vec<(String, u64)>, bool) = self
            .db
            .with_connection(|conn| {
                let queued = conn
                    .prepare("SELECT global_id, seq FROM replica_restore ORDER BY seq")?
                    .query_map([], |row| Ok((row.get(0)?, row.get::<_, i64>(1)? as u64)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                // Restore holds have the "opening <seq> again: …" reason
                // below, even in stores last opened by an older build.
                let restore_held = conn.query_row(
                    "SELECT COALESCE(held_why GLOB 'opening [0-9]* again: *', 0)
                     FROM replica_state WHERE id = 1",
                    [],
                    |row| row.get(0),
                )?;
                Ok::<_, rusqlite::Error>((queued, restore_held))
            })
            .map_err(|error| error.to_string())?;
        let restored = !queued.is_empty();
        for (index, (global, seq)) in queued.into_iter().enumerate() {
            if index != 0 && index % BATCH == 0 {
                admission.boundary().await?;
            } else {
                admission.checkpoint().await?;
            }
            let message = self
                .hub
                .get(seq)
                .await
                .map_err(|error| format!("reading message {seq} again: {error}"))?;
            let (opening, auth_failure) = match &message {
                None => (Opening::Skip(Rejection {
                    reason: format!("the hub no longer holds message {seq}, which decides {global} on every computer; this computer keeps the row as it is"),
                    global_id: None,
                }), false),
                Some(message) => {
                    let (mut openings, auth_failure) = self.open(admission, std::slice::from_ref(message)).await?;
                    (openings.pop().expect("one opening per message"), auth_failure)
                }
            };
            if auth_failure {
                admission.boundary().await?;
            } else {
                admission.checkpoint().await?;
            }
            let changes = match (message, opening) {
                (
                    _,
                    Opening::Hold {
                        why,
                        alert,
                        missing,
                    },
                ) => {
                    return Err(self
                        .hold(&format!("opening {seq} again: {why}"), alert, missing)
                        .into())
                }
                (Some(message), Opening::Body(body)) if body.global_id == global => self
                    .db
                    .with_connection(|conn| restore_message(conn, &self.box_id, &message, &body))
                    .map_err(|error| format!("applying {seq} again: {error}"))?,
                (_, opening) => {
                    let why = match opening {
                        Opening::Skip(rejection) => rejection.reason,
                        _ => format!("message {seq} names another row than {global}"),
                    };
                    tracing::error!(
                        global_id = %global,
                        reason = %why,
                        "ck-mc: replica: reading the memory again"
                    );
                    self.db
                        .with_connection(|conn| {
                            conn.execute(
                                "DELETE FROM replica_restore WHERE global_id = ?1 AND seq = ?2",
                                params![global, seq as i64],
                            )
                        })
                        .map_err(|error| error.to_string())?;
                    Vec::new()
                }
            };
            for change in changes {
                self.db.changed(change);
            }
        }
        // Restore does not advance the stream position. Clear its hold
        // once the queue stops blocking, but keep a hold on a new arrival
        // until following the stream actually passes that message.
        if restore_held {
            self.db
                .with_connection(|conn| {
                    conn.execute(
                        "UPDATE replica_state
                         SET held_epoch = NULL, held_since = NULL, held_why = NULL WHERE id = 1",
                        [],
                    )
                })
                .map_err(|error| format!("clearing the restore hold: {error}"))?;
            self.release();
        }
        Ok(restored)
    }

    /// Read again the messages another build couldn't read ([`unread`]), in
    /// stream order, at most one batch a round, so following the stream goes
    /// on between batches. Each is applied, or recorded again under this
    /// build's name when this one can't read it either. Returns how many
    /// were read.
    ///
    /// None of them holds the stream, which is past them already. When the
    /// hub or the vault doesn't answer, the next round goes on from the same
    /// message. One that no longer opens, or can't be applied, keeps its
    /// record for the next start of the engine.
    async fn reread(&self, admission: &Admission<'_>) -> Result<usize, RoundError> {
        let after = self.reread_to.load(Ordering::SeqCst);
        if after == i64::MAX {
            return Ok(0);
        }
        let sequences = self
            .db
            .with_connection(|conn| -> rusqlite::Result<Vec<i64>> {
                conn.prepare(&format!(
                    "SELECT DISTINCT stream_seq FROM replica_rejects
                      WHERE {UNREAD} AND reason NOT GLOB ?1 AND stream_seq > ?2
                      ORDER BY stream_seq LIMIT ?3"
                ))?
                .query_map(params![unread("*"), after, BATCH as i64], |row| row.get(0))?
                .collect()
            })
            .map_err(|error| error.to_string())?;
        if sequences.is_empty() {
            self.reread_to.store(i64::MAX, Ordering::SeqCst);
            return Ok(0);
        }
        let mut read = 0;
        let mut messages = Vec::new();
        for seq in sequences {
            admission.checkpoint().await?;
            match self.hub.get(seq as u64).await {
                Ok(Some(message)) => messages.push(message),
                Ok(None) => {
                    // No build can read it any more: the record ages out.
                    self.db
                        .with_connection(|conn| {
                            conn.execute(
                                &format!(
                                    "UPDATE replica_rejects SET reason = ?2
                                      WHERE stream_seq = ?1 AND {UNREAD}"
                                ),
                                params![
                                    seq,
                                    "the hub no longer holds this message, which an earlier build could not read"
                                ],
                            )
                        })
                        .map_err(|error| error.to_string())?;
                    read += 1;
                }
                Err(error) => {
                    tracing::debug!(%seq, %error, "ck-mc: replica: reading a message an earlier build could not read failed");
                    break;
                }
            }
        }
        for batch in batches(&messages) {
            let openings = match self.open(admission, batch).await {
                Ok((openings, _)) => openings,
                Err(RoundError::Held) => return Err(RoundError::Held),
                Err(RoundError::Failed(_)) => return Ok(read),
            };
            for (message, opening) in batch.iter().zip(openings) {
                admission.checkpoint().await?;
                let body = match opening {
                    Opening::Body(body) => Some(Ok(Incoming::Row(body))),
                    Opening::Removal(body) => match self.reviewed_writer(admission, &body).await {
                        Ok(reviewed_writer) => Some(Ok(Incoming::Removal(body, reviewed_writer))),
                        Err(RoundError::Held) => return Err(RoundError::Held),
                        Err(RoundError::Failed(_)) => return Ok(read),
                    },
                    Opening::Skip(rejection) if rejection.reason.starts_with(&unread("")) => {
                        Some(Err(rejection))
                    }
                    // The message no longer opens, or doesn't open now. Its
                    // record names what was found when it did, so it stays.
                    Opening::Skip(_) | Opening::Hold { .. } => None,
                };
                if let Some(body) = body {
                    match self
                        .db
                        .with_connection(|conn| reread_message(conn, &self.box_id, message, body))
                    {
                        Ok(changes) => {
                            for change in changes {
                                self.db.changed(change);
                            }
                        }
                        Err(error) => tracing::warn!(
                            seq = %message.seq,
                            %error,
                            "ck-mc: replica: applying a message an earlier build could not read failed; it is tried again at the next start"
                        ),
                    }
                }
                self.reread_to.store(message.seq as i64, Ordering::SeqCst);
                read += 1;
            }
        }
        Ok(read)
    }
}

/// `messages` cut, in order, into batches that one vault call opens each. A
/// payload is the message's plaintext in base64 with its ids, so three
/// quarters of it is just over the plaintext's size.
fn batches(mut messages: &[HubMessage]) -> impl Iterator<Item = &[HubMessage]> {
    std::iter::from_fn(move || {
        let sizes = messages.iter().map(|message| message.payload.len() * 3 / 4);
        let (batch, rest) = messages.split_at(super::seal::batch_len(sizes));
        messages = rest;
        (!batch.is_empty()).then_some(batch)
    })
}

/// The body of an opened message, checked against the envelope and the
/// subject it came on, with a snapshot this store can hold.
fn decode(bytes: &[u8], envelope: &Envelope, subject: &str) -> Result<Body, String> {
    let body: Body = serde_json::from_slice(bytes).map_err(|_| "not a message body".to_owned())?;
    if body.global_id != envelope.global_id || body.revision != envelope.revision {
        return Err("the body names another message".into());
    }
    if !matches!(body.kind.as_str(), "memory" | "observation" | "primer") {
        return Err(format!("unknown kind {}", body.kind));
    }
    let subject_kind = subject.split('.').nth(3).unwrap_or_default();
    let expected = match subject_kind {
        "project" | "workspace" | "global" | "agent" => "memory",
        other => other,
    };
    if body.kind != expected {
        return Err(format!("a {} body on a {subject_kind} subject", body.kind));
    }
    if body.change == "delete" {
        return Ok(body);
    }
    let Some(snapshot) = body.snapshot.as_ref() else {
        return Err("no snapshot".into());
    };
    validate(&body.kind, snapshot)?;
    // The snapshot's level and owner must be the ones its subject names, so
    // a row never lands under an owner the stream didn't file it under.
    let text = |column: &str| snapshot.get(column).and_then(Value::as_str);
    let (level, owner) = match body.kind.as_str() {
        "memory" => (text("level"), text("owner_id").unwrap_or_default()),
        "primer" => (None, text("project_path").unwrap_or_default()),
        _ => (None, "all"),
    };
    let named = wire::subject(&body.kind, level, owner)?;
    if named != subject {
        return Err(format!(
            "the snapshot belongs on {named}, not on the subject it came on"
        ));
    }
    Ok(body)
}

#[cfg(test)]
#[path = "removal_compat_tests.rs"]
mod removal_compat_tests;

/// The memory levels a snapshot may carry.
const LEVELS: [&str; 4] = ["project", "workspace", "global", "agent"];

/// Whether `snapshot` holds every value the store requires of a row of
/// `kind`, as its `NOT NULL` and `CHECK` constraints say, so a valid
/// message never breaks those constraints when it is applied.
fn validate(kind: &str, snapshot: &Map<String, Value>) -> Result<(), String> {
    let present = |column: &str| snapshot.get(column).is_some_and(|value| !value.is_null());
    let text = |column: &str| -> Result<(), String> {
        match snapshot.get(column) {
            Some(Value::String(_)) => Ok(()),
            _ => Err(format!("the snapshot's {column} is not text")),
        }
    };
    let number = |column: &str| -> Result<(), String> {
        match snapshot.get(column) {
            Some(Value::Number(_)) => Ok(()),
            _ => Err(format!("the snapshot's {column} is not a number")),
        }
    };
    // Columns with a default that may be left out, never sent as null.
    let not_null = |columns: &[&str]| -> Result<(), String> {
        match columns
            .iter()
            .find(|column| snapshot.get(**column).is_some_and(Value::is_null))
        {
            Some(column) => Err(format!("the snapshot's {column} is null")),
            None => Ok(()),
        }
    };
    let one_of = |column: &str, allowed: &[&str], nullable: bool| -> Result<(), String> {
        match snapshot.get(column) {
            None => Ok(()),
            Some(Value::Null) if nullable => Ok(()),
            Some(Value::String(value)) if allowed.contains(&value.as_str()) => Ok(()),
            Some(Value::Number(value)) if allowed.contains(&value.to_string().as_str()) => Ok(()),
            Some(_) => Err(format!("the snapshot's {column} is not one of {allowed:?}")),
        }
    };
    let array = |column: &str| -> Result<(), String> {
        match snapshot.get(column) {
            None | Some(Value::Null) | Some(Value::Array(_)) => Ok(()),
            Some(_) => Err(format!("the snapshot's {column} is not a list")),
        }
    };
    match kind {
        "memory" => {
            for column in [
                "owner_id",
                "category",
                "origin_category",
                "content",
                "normalized_hash",
            ] {
                text(column)?;
            }
            for column in ["first_seen_at", "created_at"] {
                number(column)?;
            }
            one_of("level", &LEVELS, false)?;
            if !present("level") {
                return Err("the snapshot has no level".into());
            }
            not_null(&["scope", "shareable", "mural_cue_rejection_count"])?;
            one_of("authority", &["learned", "policy"], false)?;
            one_of("epistemic", &["confirmed", "claimed"], true)?;
            one_of("sensitive", &["0", "1"], false)?;
            one_of("safety_critical", &["0", "1"], true)?;
            for column in LINK_COLUMNS {
                match snapshot.get(column) {
                    None | Some(Value::Null) | Some(Value::String(_)) => {}
                    Some(_) => return Err(format!("the snapshot's {column} is not a global id")),
                }
            }
            for column in ["merged_from", "files", "supersedes", "conflicts"] {
                array(column)?;
            }
        }
        "observation" => {
            text("content")?;
            number("created_at")?;
        }
        _ => {
            text("project_path")?;
            text("question")?;
            number("created_at")?;
            not_null(&["answer", "total_support"])?;
            one_of("status", &["active", "archived"], false)?;
        }
    }
    Ok(())
}

/// What applying one message did.
enum Applied {
    /// Changes to report once the transaction commits.
    Changed(Vec<Change>),
    /// A valid message skipped by deduplication or a dreamer fence.
    Skipped,
}

enum Incoming {
    Row(Body),
    /// A removal, and whether the row it names was last written by one of
    /// the computers it lists ([`Replica::reviewed_writer`]).
    Removal(super::removal::Tombstone, bool),
}

/// Apply one message, count a routine skip, or record a bad message;
/// either way the stream position moves past it. A store error leaves the
/// position where it was: the transaction rolls back, nothing of the
/// message stays, and it is read again on the next round.
fn apply_message(
    conn: &mut Connection,
    box_id: &str,
    message: &HubMessage,
    body: Result<Incoming, Rejection>,
) -> rusqlite::Result<Vec<Change>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let changes = apply_incoming(&tx, box_id, message, body)?;
    advance(&tx, message)?;
    tx.commit()?;
    Ok(changes)
}

/// Apply one message another build couldn't read, in place of its record.
/// The stream position is past it already and stays. The message may be
/// older than what the row holds now; the stream's order decides, as for
/// any arrival.
fn reread_message(
    conn: &mut Connection,
    box_id: &str,
    message: &HubMessage,
    body: Result<Incoming, Rejection>,
) -> rusqlite::Result<Vec<Change>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        &format!("DELETE FROM replica_rejects WHERE stream_seq = ?1 AND {UNREAD}"),
        [message.seq as i64],
    )?;
    let removed = match &body {
        Ok(Incoming::Row(body)) => removed_unread(&tx, box_id, body)?,
        _ => false,
    };
    let changes = if removed {
        Vec::new()
    } else {
        apply_incoming(&tx, box_id, message, body)?
    };
    tx.commit()?;
    Ok(changes)
}

/// Whether a project removal took exactly this content while the row was
/// still unread here. The removal found no row to delete then, and applying
/// the row now would bring the removed memory back.
fn removed_unread(tx: &Connection, box_id: &str, body: &Body) -> rusqlite::Result<bool> {
    let Some(snapshot) = &body.snapshot else {
        return Ok(false);
    };
    if let Some(local) = known(tx, &body.global_id)?.and_then(|found| found.local) {
        if exists(tx, table(&body.kind), local)? {
            return Ok(false);
        }
    }
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM project_removal_tombstones
                        WHERE global_id = ?1 AND digest = ?2 AND computer = ?3)",
        params![
            body.global_id,
            super::removal::digest(&body.kind, snapshot.clone()),
            box_id
        ],
        |row| row.get(0),
    )
}

/// Apply `body`, the message `message`, or record why it can't be, under
/// the apply marker.
fn apply_incoming(
    tx: &Transaction<'_>,
    box_id: &str,
    message: &HubMessage,
    body: Result<Incoming, Rejection>,
) -> rusqlite::Result<Vec<Change>> {
    tx.execute("INSERT INTO replica_applying (applying) VALUES (1)", [])?;
    let changes = match body {
        Ok(Incoming::Removal(body, reviewed_writer)) => {
            apply_removal(tx, box_id, message, &body, reviewed_writer)?
        }
        Ok(Incoming::Row(body)) => {
            let mut changes = match apply_body(tx, box_id, message.seq, &message.subject, &body)? {
                Applied::Changed(changes) => changes,
                Applied::Skipped => {
                    tx.execute(
                        "INSERT INTO schema_migrations_meta (key, value) VALUES (?1, '1')
                     ON CONFLICT (key) DO UPDATE SET value = CAST(value AS INTEGER) + 1",
                        [super::ROUTINE_SKIPS_KEY],
                    )?;
                    Vec::new()
                }
            };
            // Snapshot ordering only decides content. An older or passed-over
            // edit still protects the same memory from nightly changes.
            retain_person_edit(tx, &body, &mut changes)?;
            changes
        }
        Err(rejection) => {
            reject(tx, message, &rejection)?;
            Vec::new()
        }
    };
    tx.execute("DELETE FROM replica_applying", [])?;
    Ok(changes)
}

/// Apply `body`, read again from the stream at `message.seq` because this
/// computer's own change of its row can no longer win ([`reconcile`]), if
/// that message still decides the row: it was not fenced when it was
/// applied first, so the fence doesn't decide again, and the row's order
/// and this computer's own changes do, as for any arrival.
fn restore_message(
    conn: &mut Connection,
    box_id: &str,
    message: &HubMessage,
    body: &Body,
) -> rusqlite::Result<Vec<Change>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute("INSERT INTO replica_applying (applying) VALUES (1)", [])?;
    let queued = tx.execute(
        "DELETE FROM replica_restore WHERE global_id = ?1 AND seq = ?2",
        params![body.global_id, message.seq as i64],
    )?;
    let mut changes = Vec::new();
    if queued > 0 {
        let table = table(&body.kind);
        if let Some(found) = known(&tx, &body.global_id)? {
            let local = match found.local {
                Some(local) if exists(&tx, table, local)? => Some(local),
                _ => None,
            };
            if let (None, Some(local), Some(winner)) = (found.deleted_at, local, found.seq) {
                if winner == message.seq as i64 && body.change != "delete" {
                    changes = arrive(&tx, box_id, table, local, message.seq, body)?;
                }
            }
        }
        retain_person_edit(&tx, body, &mut changes)?;
    }
    tx.execute("DELETE FROM replica_applying", [])?;
    tx.commit()?;
    Ok(changes)
}

fn reject(tx: &Connection, message: &HubMessage, rejection: &Rejection) -> rusqlite::Result<()> {
    let reason = &rejection.reason;
    tracing::info!(seq = %message.seq, %reason, "ck-mc: replica: skipped a stream message");
    tx.execute(
        "INSERT INTO replica_rejects (stream_seq, subject, global_id, reason, recorded_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            message.seq as i64,
            message.subject,
            rejection.global_id,
            reason,
            now_ms()
        ],
    )?;
    Ok(())
}

/// The stream position moves past `message`: its sequence and message id
/// are stored, so the next consumer can check that the stream still holds
/// this message there ([`Replica::check_stream`]). A recorded fleet-epoch
/// hold ends here, because the position now moves past the message that
/// was held.
fn advance(tx: &Connection, message: &HubMessage) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE replica_state
            SET stream_message_id = CASE WHEN ?1 >= stream_seq THEN ?2 ELSE stream_message_id END,
                stream_seq = MAX(stream_seq, ?1),
                held_epoch = NULL, held_since = NULL, held_why = NULL
          WHERE id = 1",
        params![message.seq as i64, message.message_id],
    )?;
    Ok(())
}

/// What this store knows of a global id: its local row, when it was
/// deleted, and the revision and stream sequence of the message that
/// decides its state.
struct Known {
    local: Option<i64>,
    deleted_at: Option<i64>,
    revision: Option<i64>,
    seq: Option<i64>,
    written: Option<i64>,
    undone: Option<i64>,
    subject: Option<String>,
}

fn known(tx: &Connection, global: &str) -> rusqlite::Result<Option<Known>> {
    tx.query_row(
        "SELECT local_id, deleted_at, revision, seq, written, undone, subject FROM replica_ids
          WHERE global_id = ?1",
        [global],
        |row| {
            Ok(Known {
                local: row.get(0)?,
                deleted_at: row.get(1)?,
                revision: row.get(2)?,
                seq: row.get(3)?,
                written: row.get(4)?,
                undone: row.get(5)?,
                subject: row.get(6)?,
            })
        },
    )
    .optional()
}

/// Record that the content of the message deciding `global`'s row is
/// written to the row now, over every outbox row up to `outbox`: those of
/// this computer's own changes are under it. `None` is an arrival written
/// over all of them, which undoes nothing of this computer's; `Some` is this
/// computer's own change, at that outbox row, that decides the row now.
fn written(tx: &Connection, global: &str, outbox: Option<i64>) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE replica_ids
            SET written = COALESCE(?2, (SELECT COALESCE(MAX(id), 0) FROM replica_outbox)),
                undone = CASE WHEN ?2 IS NULL THEN NULL ELSE undone END
          WHERE global_id = ?1",
        params![global, outbox],
    )?;
    Ok(())
}

fn exists(tx: &Connection, table: &Table, id: i64) -> rusqlite::Result<bool> {
    tx.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM {} WHERE id = ?1)", table.name),
        [id],
        |row| row.get(0),
    )
}

/// Whether this computer's outbox waits for its own message `body`: a row
/// sent or being sent for the same global id at that revision, under the
/// store id the message names.
fn own_known(tx: &Connection, body: &Body) -> rusqlite::Result<bool> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM replica_outbox
                        WHERE global_id = ?1 AND revision = ?2 AND sender = ?3
                          AND state IN ('sending', 'published'))",
        params![body.global_id, body.revision, body.writer.store_id],
        |row| row.get(0),
    )
}

/// Record that the message at `seq`, `body` on `subject`, decides its
/// row: its revision and sequence; its sender, among the senders applied
/// at that revision, so a later copy of the same message is skipped
/// ([`applied_before`]); and its subject, where the row's tombstone goes
/// ([`super::schema`]).
fn decides(tx: &Connection, body: &Body, seq: u64, subject: &str) -> rusqlite::Result<()> {
    let (level, owner) = subject_owner(subject);
    tx.execute(
        "UPDATE replica_ids SET revision = ?2, seq = ?3, subject = ?4, level = ?5, owner = ?6
          WHERE global_id = ?1",
        params![
            body.global_id,
            body.revision,
            seq as i64,
            subject,
            level,
            owner
        ],
    )?;
    tx.execute(
        "DELETE FROM replica_applied WHERE global_id = ?1 AND revision <> ?2",
        params![body.global_id, body.revision],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO replica_applied (global_id, revision, sender) VALUES (?1, ?2, ?3)",
        params![body.global_id, body.revision, body.writer.store_id],
    )?;
    Ok(())
}

/// Whether this computer applied `body`'s message before: the same global
/// id, revision and sender as a message applied at the row's deciding
/// revision. JetStream stores a message id once only within its duplicate
/// window, so a send tried again after that window is stored again, later
/// in the stream. Every computer skips that copy alike, so it never wins
/// over a change another computer made at the same revision meanwhile, and
/// the store that sent it doesn't take it for a message of a copy of
/// itself.
fn applied_before(tx: &Connection, body: &Body) -> rusqlite::Result<bool> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM replica_applied
                        WHERE global_id = ?1 AND revision = ?2 AND sender = ?3)",
        params![body.global_id, body.revision, body.writer.store_id],
        |row| row.get(0),
    )
}

/// A different snapshot was written to a live row here. Keep the removal
/// outcome and any unsent payload, but let later edits return to the reviewed
/// content. Receiving this computer's own message back does not write its
/// snapshot or recreate a row.
fn clear_removal_guard(tx: &Connection, global: &str, box_id: &str) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE project_removal_tombstones SET digest = NULL
          WHERE global_id = ?1 AND computer = ?2 AND digest IS NOT NULL
            AND state IN ('pending', 'sent', 'applied', 'abandoned')",
        params![global, box_id],
    )?;
    Ok(())
}

fn apply_body(
    tx: &Transaction,
    box_id: &str,
    seq: u64,
    subject: &str,
    body: &Body,
) -> rusqlite::Result<Applied> {
    let table = table(&body.kind);
    let active_guard = body.snapshot.is_some()
        && tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM project_removal_tombstones
                           WHERE global_id = ?1 AND computer = ?2 AND digest IS NOT NULL
                             AND state IN ('pending', 'sent', 'applied', 'abandoned'))",
            params![body.global_id, box_id],
            |row| row.get::<_, bool>(0),
        )?;
    if active_guard {
        let snapshot = body
            .snapshot
            .as_ref()
            .expect("only snapshots have a replay guard");
        let reviewed_replay = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM project_removal_tombstones
                           WHERE global_id = ?1 AND digest = ?2 AND computer = ?3
                             AND state IN ('pending', 'sent', 'applied', 'abandoned'))",
            params![
                body.global_id,
                super::removal::digest(&body.kind, snapshot.clone()),
                box_id
            ],
            |row| row.get::<_, bool>(0),
        )?;
        if reviewed_replay {
            // An in-flight copy can echo after the conditional delete. It
            // still settles its own outbox record, but not the deleted row.
            settle_own(tx, body)?;
            return Ok(Applied::Skipped);
        }
    }
    if body.change != "delete" && applied_before(tx, body)? {
        return Ok(Applied::Skipped);
    }
    // A message this store's outbox waits for is its own. A store copied
    // here from another computer may hold rows that computer was still
    // sending under its own store id, which this store no longer has
    // ([`super::moved_here`]). Whichever of the two computers the stream
    // got such a message from, it carries the snapshot the row froze when
    // it was first claimed, so it settles the row here too. A message under
    // this store's current id is its own only when this computer sent it:
    // from anywhere else it is a copy's, and the store takes a new id.
    let store = super::store_id(tx)?;
    let own =
        (body.writer.box_id == box_id || body.writer.store_id != store) && own_known(tx, body)?;
    if !own && body.writer.store_id == store {
        super::new_store_id(
            tx,
            "the stream holds a message sent under this store's id that this store doesn't know; a copy of the store, or an earlier or later state of it, sent it",
        )?;
    }
    let found = known(tx, &body.global_id)?;
    let local = match found.as_ref().and_then(|found| found.local) {
        Some(local) if exists(tx, table, local)? => Some(local),
        _ => None,
    };
    if found
        .as_ref()
        .is_some_and(|found| found.deleted_at.is_some())
        || (own && body.change == "delete")
    {
        // Deleted here: no change brings the row back.
        if own {
            settle_own(tx, body)?;
        }
        // A memory deleted here may have held a fact for memories archived
        // here for it. Every computer that still held it decides that fact
        // again when it applies the tombstone; this computer does the same
        // at the same place in the stream, whoever's tombstone comes first.
        let mut changes = Vec::new();
        if let ("delete", true, Some(local)) = (
            body.change.as_str(),
            table.kind == MEMORIES.kind,
            found.as_ref().and_then(|found| found.local),
        ) {
            changes = survivor_deleted(tx, local)?;
        }
        return Ok(Applied::Changed(changes));
    }
    if body.change == "delete" {
        return tombstone(tx, table, body, subject, local).map(Applied::Changed);
    }
    let fenced = fenced(tx, subject, body)?;
    let winner = !fenced
        && found
            .as_ref()
            .and_then(|found| Some((found.revision?, found.seq.unwrap_or(0))))
            // A message read again late may be older than the deciding one.
            .is_none_or(|deciding| (body.revision, seq as i64) > deciding);
    if winner && table.kind == MEMORIES.kind {
        // Decode already checked that the subject names the snapshot's owner.
        // The chat id can differ from the agent that owns its private memories.
        let (level, owner) = subject_owner(subject);
        if level.as_deref() == Some("agent")
            && tx
                .prepare_cached(&format!(
                    "SELECT 1 FROM retire_chats WHERE agent_id = ?1
                       AND state IN {} LIMIT 1",
                    mc_db::closed_chats::CLOSED_STATES,
                ))?
                .exists([&owner])?
        {
            if own {
                settle_own(tx, body)?;
            }
            let changes = tombstone(tx, table, body, subject, local)?;
            // The sender already shared this id, even if this store never had
            // a local row. Queue its tombstone without inserting its text.
            tx.execute(
                "INSERT INTO replica_outbox
                     (kind, local_id, revision, base_revision, change, created_at,
                      actor, global_id, level, owner, frozen)
                 VALUES ('memory', ?1, ?2, ?3, 'delete', ?4, 'ck-mc', ?5, 'agent', ?6, 'null')",
                params![
                    local.unwrap_or(0),
                    body.revision.saturating_add(1),
                    body.revision,
                    now_ms(),
                    body.global_id,
                    owner
                ],
            )?;
            return Ok(Applied::Changed(changes));
        }
    }
    if own {
        // This computer's own change is in the stream now. If it doesn't
        // decide its row (fenced, or a later revision is in the stream), its
        // row is brought to what every other computer holds before the
        // outbox rows that waited for it are settled.
        let mut changes = Vec::new();
        if winner {
            decides(tx, body, seq, subject)?;
            // The row shows this change, or a later one of this computer's
            // written over it.
            let own_row: Option<i64> = tx.query_row(
                "SELECT MAX(id) FROM replica_outbox
                  WHERE global_id = ?1 AND revision = ?2 AND sender = ?3
                    AND state IN ('sending', 'published')",
                params![body.global_id, body.revision, body.writer.store_id],
                |row| row.get(0),
            )?;
            written(tx, &body.global_id, Some(own_row.unwrap_or(0)))?;
            for done in ["replica_passed", "replica_restore"] {
                tx.execute(
                    &format!("DELETE FROM {done} WHERE global_id = ?1"),
                    [&body.global_id],
                )?;
            }
            // The row's own snapshot decides it now, and it carried the
            // row's links as they stood here: a link an older arrival named
            // to a memory not here yet went out as none. That link no
            // longer belongs to the row, so its target arriving later must
            // not set it ([`resolve_pending`]).
            if let (Some(local), true) = (local, table.kind == MEMORIES.kind) {
                tx.execute(
                    "DELETE FROM replica_pending_links WHERE kind = 'memory' AND local_id = ?1",
                    [local],
                )?;
            }
        }
        if let Some(local) = local {
            changes.extend(reconcile(tx, box_id, table, local)?);
        }
        settle_own(tx, body)?;
        changes.extend(settled(tx, table, body)?);
        changes.dedup();
        return Ok(Applied::Changed(changes));
    }
    if fenced {
        return Ok(Applied::Skipped);
    }
    let Some(local) = local else {
        if !winner {
            return Ok(Applied::Changed(Vec::new()));
        }
        let snapshot = body.snapshot.as_ref().expect("checked when decoded");
        let local = insert(tx, table, body, snapshot, seq)?;
        if active_guard {
            clear_removal_guard(tx, &body.global_id, box_id)?;
        }
        decides(tx, body, seq, subject)?;
        written(tx, &body.global_id, None)?;
        let mut changes = Vec::new();
        if table.kind == MEMORIES.kind {
            children(tx, local, snapshot)?;
            journal(tx, local, body, seq, "replica_apply")?;
        }
        resolve_pending(tx, &body.global_id, local)?;
        changes.extend(owner_change(tx, table, local)?);
        return Ok(Applied::Changed(changes));
    };
    if !winner {
        // A message the row's deciding one beats changes nothing, but it may
        // have fenced a change of this computer's own.
        return reconcile(tx, box_id, table, local).map(Applied::Changed);
    }
    decides(tx, body, seq, subject)?;
    arrive(tx, box_id, table, local, seq, body).map(Applied::Changed)
}

fn apply_removal(
    tx: &Transaction<'_>,
    box_id: &str,
    message: &HubMessage,
    body: &super::removal::Tombstone,
    reviewed_writer: bool,
) -> rusqlite::Result<Vec<Change>> {
    let subject = message.subject.as_str();
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM project_removal_tombstones WHERE removal_id = ?1 AND global_id = ?2 AND computer = ?3)",
        params![body.removal_id, body.global_id, box_id],
        |row| row.get::<_, bool>(0),
    )? {
        return Ok(Vec::new());
    }
    let table = table(&body.row_kind);
    let found = known(tx, &body.global_id)?;
    let subject_matches = found.as_ref().and_then(|row| row.subject.as_deref()) == Some(subject);
    let local = found.as_ref().and_then(|row| row.local);
    let local = match local {
        Some(local) if exists(tx, table, local)? => Some(local),
        _ => None,
    };
    // The list protects a copy on a computer the person did not review. A row
    // whose last change came from a listed computer is no copy of that kind.
    let covered = reviewed_writer || body.shared_with.iter().any(|id| id == box_id);
    // A removal read again late can find a row that changed after it. Every
    // computer that removed its copy has read that change since, so a row
    // that stays needs no sending again.
    let changed_since = found
        .as_ref()
        .and_then(|row| row.seq)
        .is_some_and(|seq| seq > message.seq as i64);
    let mut changes = Vec::new();
    let mut state = "kept";
    if let Some(local) = local {
        // Even a matching live digest can hide an older frozen write and a
        // newer edit that reverted it. Let both writes settle normally.
        if let Some(current) =
            super::removal::settled_digest(tx, table.kind, local, &body.global_id)?
        {
            if covered && subject_matches && current == body.digest {
                changes = purge_for_removal(tx, table, local, &body.global_id)?;
                state = "applied";
            } else if !changed_since {
                let revision: i64 = tx.query_row(
                    &format!("SELECT revision FROM {} WHERE id = ?1", table.name),
                    [local],
                    |row| row.get(0),
                )?;
                let revision = revision
                    .max(found.and_then(|found| found.revision).unwrap_or_default())
                    .saturating_add(1);
                super::raise_to(tx, table, local, revision)?;
                super::publish::queue_again(
                    tx,
                    table.kind,
                    local,
                    revision,
                    &super::store_id(tx)?,
                )?;
            }
        }
    }
    tx.execute(
        "INSERT INTO project_removal_tombstones (removal_id,computer,global_id,row_kind,digest,subject,state)
         VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![body.removal_id, box_id, body.global_id, body.row_kind, body.digest, subject, state],
    )?;
    Ok(changes)
}

pub(super) fn purge_for_removal(
    tx: &Transaction<'_>,
    table: &Table,
    local: i64,
    global: &str,
) -> rusqlite::Result<Vec<Change>> {
    let mut changes = owner_change(tx, table, local)?
        .into_iter()
        .collect::<Vec<_>>();
    if table.kind == "memory" {
        let fact = fact_of(tx, local)?;
        // Keeper rows owned by this memory are derived data, just like
        // embeddings and search rows; the person's purge removes them too.
        crate::memory_writes::person::purge_replica_tombstone(tx, local)?;
        tx.execute("DELETE FROM replica_derived WHERE local_id = ?1", [local])?;
        changes.extend(survivor_deleted(tx, local)?);
        if let Some(fact) = fact {
            settle_fact(tx, &fact)?;
        }
    } else {
        tx.execute(
            &format!("DELETE FROM {} WHERE id = ?1", table.name),
            [local],
        )?;
    }
    tx.execute(
        "DELETE FROM replica_outbox WHERE kind = ?1 AND local_id = ?2 AND state NOT IN ('sending', 'published')",
        params![table.kind, local],
    )?;
    tx.execute(
        "DELETE FROM replica_pending_links WHERE kind = ?1 AND local_id = ?2",
        params![table.kind, local],
    )?;
    tx.execute("DELETE FROM replica_restore WHERE global_id = ?1", [global])?;
    tx.execute("DELETE FROM replica_passed WHERE global_id = ?1", [global])?;
    // Do not write deleted_at. Unlike a person delete, a later arrival may
    // hold another revision which must be allowed to recreate this global id.
    tx.execute(
        "UPDATE replica_ids SET local_id = NULL WHERE global_id = ?1",
        [global],
    )?;
    Ok(changes)
}

/// The outbox rows that waited for this computer's own message `body` to
/// come back are settled.
fn settle_own(tx: &Connection, body: &Body) -> rusqlite::Result<()> {
    tx.execute(
        "DELETE FROM replica_outbox
          WHERE global_id = ?1 AND state IN ('sending', 'published') AND revision <= ?2",
        params![body.global_id, body.revision],
    )?;
    Ok(())
}

/// An arrival at `seq` that decides row `local` now, by the stream's
/// order. A change of this computer's own that will still win once it
/// lands passes it over, and it is kept for when that change can no longer
/// win: it is what every other computer holds meanwhile. Otherwise it
/// applies, and this computer's own changes still waiting to be sent go
/// (their text stays in the history).
fn arrive(
    tx: &Connection,
    box_id: &str,
    table: &Table,
    local: i64,
    seq: u64,
    body: &Body,
) -> rusqlite::Result<Vec<Change>> {
    if own_change_ahead(tx, table, local, body)? {
        tx.execute(
            "INSERT OR REPLACE INTO replica_passed (global_id, seq, revision, body)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                body.global_id,
                seq as i64,
                body.revision,
                serde_json::to_string(body).expect("a body serializes")
            ],
        )?;
        return reconcile(tx, box_id, table, local);
    }
    let changes = apply_arrival_snapshot(tx, box_id, table, local, body, seq)?;
    tx.execute(
        "DELETE FROM replica_outbox
          WHERE kind = ?1 AND local_id = ?2 AND state NOT IN ('sending', 'published')
            AND change <> 'delete'",
        params![table.kind, local],
    )?;
    written(tx, &body.global_id, None)?;
    for done in ["replica_passed", "replica_restore"] {
        tx.execute(
            &format!("DELETE FROM {done} WHERE global_id = ?1"),
            [&body.global_id],
        )?;
    }
    Ok(changes)
}

/// Why a history row says its text was replaced: by an arrival from
/// another computer.
const FROM_ANOTHER: &str = "superseded by a change from another computer";

/// Why a history row says its text was replaced: this computer's own
/// change, which the other computers never apply, was undone.
const UNDONE: &str = "a change of this computer's that no other computer applies was undone";

fn apply_arrival_snapshot(
    tx: &Connection,
    box_id: &str,
    table: &Table,
    local: i64,
    body: &Body,
    seq: u64,
) -> rusqlite::Result<Vec<Change>> {
    let changes = apply_snapshot(tx, table, local, body, seq, FROM_ANOTHER)?;
    clear_removal_guard(tx, &body.global_id, box_id)?;
    Ok(changes)
}

/// Write `body`'s snapshot over row `local`, as an arrival does, with `why`
/// for the history row of any text it replaces.
fn apply_snapshot(
    tx: &Connection,
    table: &Table,
    local: i64,
    body: &Body,
    seq: u64,
    why: &str,
) -> rusqlite::Result<Vec<Change>> {
    let snapshot = body.snapshot.as_ref().expect("checked when decoded");
    let mut changes = Vec::new();
    changes.extend(owner_change(tx, table, local)?);
    update(tx, table, local, body, snapshot, why)?;
    if table.kind == MEMORIES.kind {
        children(tx, local, snapshot)?;
        journal(tx, local, body, seq, "replica_apply")?;
    }
    resolve_pending(tx, &body.global_id, local)?;
    changes.extend(owner_change(tx, table, local)?);
    changes.dedup();
    Ok(changes)
}

/// The dreamer role a change on `subject` belongs to: a project's or a
/// workspace's memories and a project's primers are their owner's
/// (`dreamer.<owner>`), global memories and observations the person's
/// (`dreamer.global`). The capture triggers name a row's role by the same
/// rule ([`super::schema`]), and [`decode`] has checked that a snapshot's
/// owner is the one its subject names.
fn subject_role(subject: &str) -> Option<String> {
    let mut parts = subject.splitn(5, '.');
    let kind = parts.nth(3)?;
    let owner = parts.next()?;
    Some(match kind {
        "global" | "observation" => "dreamer.global".to_owned(),
        _ => format!("dreamer.{owner}"),
    })
}

/// The level and owner a subject names, as `replica_ids` keeps them with
/// the subject a row was last sent under, for its tombstone
/// ([`super::publish`] forms the subject from them again): a memory's
/// level and owner, a primer's project, nothing for an observation.
fn subject_owner(subject: &str) -> (Option<String>, Option<String>) {
    let mut parts = subject.splitn(5, '.');
    let (Some(kind), Some(owner)) = (parts.nth(3), parts.next()) else {
        return (None, None);
    };
    match kind {
        "project" | "workspace" | "global" | "agent" => {
            (Some(kind.to_owned()), Some(owner.to_owned()))
        }
        "primer" => (None, Some(owner.to_owned())),
        _ => (None, None),
    }
}

/// The dreamer role of row `local` as it stands here, by the same rule.
fn local_role(tx: &Connection, table: &Table, local: i64) -> rusqlite::Result<Option<String>> {
    let sql = match table.kind {
        "memory" => {
            "SELECT CASE WHEN level = 'global' THEN 'dreamer.global' ELSE 'dreamer.' || owner_id END
               FROM memories WHERE id = ?1"
        }
        "primer" => "SELECT 'dreamer.' || project_path FROM primers WHERE id = ?1",
        _ => "SELECT 'dreamer.global' FROM memory_observations WHERE id = ?1",
    };
    tx.query_row(sql, [local], |row| row.get(0)).optional()
}

/// The newest lease generation the stream holds a change of `global`
/// under, for `role`.
fn fence_of(tx: &Connection, global: &str, role: &str) -> rusqlite::Result<Option<i64>> {
    tx.query_row(
        "SELECT epoch FROM replica_fences WHERE global_id = ?1 AND role = ?2",
        params![global, role],
        |row| row.get(0),
    )
    .optional()
}

/// Whether `body` is skipped as a dreamer change older than its row's
/// fence. Otherwise its epoch raises the row's fence for later changes.
///
/// A dreamer change carries the generation of the lease its run held for
/// the row's role, and Entorhinal raises a role's generation each time the
/// role changes hands, so a change under an older generation than one the
/// stream already holds a change of the same row under was written by a
/// computer that had lost the role. The fence is read from the stream
/// alone (`replica_fences`), never from this computer's own leases, so
/// every computer at the same position decides the same. A change without
/// an epoch is never fenced: no dreamer wrote it under a lease of its role.
fn fenced(tx: &Connection, subject: &str, body: &Body) -> rusqlite::Result<bool> {
    let Some(epoch) = body.writer.dreamer_epoch else {
        return Ok(false);
    };
    if body.writer.actor != "dreamer" {
        return Ok(false);
    }
    let Some(role) = subject_role(subject) else {
        return Ok(false);
    };
    if fence_of(tx, &body.global_id, &role)?.is_some_and(|fence| epoch < fence) {
        return Ok(true);
    }
    tx.execute(
        "INSERT INTO replica_fences (global_id, role, epoch) VALUES (?1, ?2, ?3)
         ON CONFLICT (global_id, role) DO UPDATE SET epoch = MAX(epoch, excluded.epoch)",
        params![body.global_id, role, epoch],
    )?;
    Ok(false)
}

/// This computer's own message `body` came back. A memory that has its
/// global id in the stream now may win or lose a fact it shares with
/// another row, so that fact is decided again ([`settle_fact`]).
fn settled(tx: &Connection, table: &Table, body: &Body) -> rusqlite::Result<Vec<Change>> {
    if table.kind != MEMORIES.kind {
        return Ok(Vec::new());
    }
    let Some(Known {
        local: Some(local), ..
    }) = known(tx, &body.global_id)?
    else {
        return Ok(Vec::new());
    };
    let mut moved = survivor_gone(tx, local)?;
    if let Some(fact) = fact_of(tx, local)? {
        moved |= settle_fact(tx, &fact)?;
    }
    Ok(if moved {
        owner_change(tx, table, local)?.into_iter().collect()
    } else {
        Vec::new()
    })
}

/// One change of this computer's own of a row, still to come back from
/// the stream.
struct Own {
    id: i64,
    state: String,
    revision: i64,
    epoch: Option<i64>,
    frozen: Option<String>,
    actor: String,
}

/// This computer's own changes of row `local`, oldest first: sent or not,
/// deletes and raised revisions left out. A `published` one stored before
/// the stream position would have come back already, so it never counts.
fn own_changes(tx: &Connection, table: &Table, local: i64) -> rusqlite::Result<Vec<Own>> {
    tx.prepare_cached(
        "SELECT id, state, revision, epoch, frozen, actor FROM replica_outbox
          WHERE kind = ?1 AND local_id = ?2 AND change <> 'delete' AND state <> 'raised'
            AND NOT (state = 'published'
                     AND stream_seq <= (SELECT stream_seq FROM replica_state WHERE id = 1))
          ORDER BY id",
    )?
    .query_map(params![table.kind, local], |row| {
        Ok(Own {
            id: row.get(0)?,
            state: row.get(1)?,
            revision: row.get(2)?,
            epoch: row.get(3)?,
            frozen: row.get(4)?,
            actor: row.get(5)?,
        })
    })?
    .collect()
}

/// Whether own change `own` of a row can still decide it once it lands,
/// with the row decided at `revision` so far and fenced at `fence` for the
/// row's role: it can be sent, its revision is at least the deciding one
/// (it lands later, so an equal one wins too), and it is not a dreamer
/// change older than the fence.
fn can_win(own: &Own, revision: i64, fence: Option<i64>) -> bool {
    matches!(own.state.as_str(), "pending" | "sending" | "published")
        && own.revision >= revision
        && !own
            .epoch
            .is_some_and(|epoch| fence.is_some_and(|fence| epoch < fence))
}

/// Whether this computer has a change of row `local` that will still
/// decide it once it lands, over `body`, which decides it now. `body`'s
/// epoch, if any, is already in the row's fence, so an own dreamer change
/// under an older generation never holds it back.
fn own_change_ahead(
    tx: &Connection,
    table: &Table,
    local: i64,
    body: &Body,
) -> rusqlite::Result<bool> {
    let fence = match local_role(tx, table, local)? {
        Some(role) => fence_of(tx, &body.global_id, &role)?,
        None => None,
    };
    Ok(own_changes(tx, table, local)?
        .iter()
        .any(|own| can_win(own, body.revision, fence)))
}

/// After the stream's deciding message or fence for row `local` moved, or
/// one of this computer's own changes of it turned out impossible to send:
/// bring the row to what it will end as on every computer.
///
/// An own change that can no longer win goes (one sent or being sent stays
/// until it comes back, and is settled then). A change that can't be sent
/// loses too when this computer passed over another computer's change for
/// it. The row then shows the newest own change that can still win: a
/// frozen one's snapshot when a newer one went. With none left, it shows
/// what decides it on every computer: the passed-over arrival kept for it
/// (`replica_passed`), or, when the own change was written over an arrival
/// applied here before, that arrival read again from the stream
/// (`replica_restore`, [`Replica::restore`]).
fn reconcile(
    tx: &Connection,
    box_id: &str,
    table: &Table,
    local: i64,
) -> rusqlite::Result<Vec<Change>> {
    let Some(global) = tx
        .query_row(
            &format!("SELECT global_id FROM {} WHERE id = ?1", table.name),
            [local],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten()
    else {
        return Ok(Vec::new());
    };
    let found = known(tx, &global)?;
    let revision = found.as_ref().and_then(|found| found.revision).unwrap_or(0);
    let undone = found.as_ref().and_then(|found| found.undone).unwrap_or(0);
    let fence = match local_role(tx, table, local)? {
        Some(role) => fence_of(tx, &global, &role)?,
        None => None,
    };
    let passed: Option<(i64, String)> = tx
        .query_row(
            "SELECT seq, body FROM replica_passed WHERE global_id = ?1",
            [&global],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let owns = own_changes(tx, table, local)?;
    let lost = |own: &Own| {
        !can_win(own, revision, fence)
            && (matches!(own.state.as_str(), "pending" | "sending" | "published")
                || passed.is_some())
    };
    let Some(newest_lost) = owns.iter().filter(|own| lost(own)).map(|own| own.id).max() else {
        return Ok(Vec::new());
    };
    let target = owns
        .iter()
        .filter(|own| can_win(own, revision, fence))
        .max_by_key(|own| own.id);
    for own in owns.iter().filter(|own| lost(own)) {
        if !matches!(own.state.as_str(), "sending" | "published") {
            tx.execute("DELETE FROM replica_outbox WHERE id = ?1", [own.id])?;
        }
    }
    match target {
        // Newer than every change that went, or every one that went was
        // undone already: the row shows it.
        Some(target) if target.id > newest_lost || undone >= newest_lost => Ok(Vec::new()),
        Some(target) => {
            let snapshot = target
                .frozen
                .as_deref()
                .and_then(|frozen| serde_json::from_str::<Option<Map<String, Value>>>(frozen).ok())
                .flatten();
            if snapshot.is_none() {
                return Ok(Vec::new());
            }
            let mut snapshot = snapshot;
            let undone_body = Body {
                kind: table.kind.to_owned(),
                global_id: global,
                revision: target.revision,
                base_revision: target.revision,
                change: "update".into(),
                writer: wire::Writer {
                    box_id: box_id.to_owned(),
                    store_id: super::store_id(tx)?,
                    actor: target.actor.clone(),
                    dreamer_epoch: target.epoch,
                },
                status_before_archive: wire::take_archive_status(&mut snapshot),
                person_edited: wire::take_person_edit(&mut snapshot),
                snapshot,
            };
            let changes = apply_snapshot(tx, table, local, &undone_body, 0, UNDONE)?;
            tx.execute(
                "UPDATE replica_ids SET undone = ?2 WHERE global_id = ?1",
                params![undone_body.global_id, newest_lost],
            )?;
            Ok(changes)
        }
        None => match passed {
            Some((seq, text)) => {
                tx.execute("DELETE FROM replica_passed WHERE global_id = ?1", [&global])?;
                let Ok(body) = serde_json::from_str::<Body>(&text) else {
                    return Ok(Vec::new());
                };
                let changes = apply_arrival_snapshot(tx, box_id, table, local, &body, seq as u64)?;
                written(tx, &global, None)?;
                Ok(changes)
            }
            None => {
                // Only a change written over the deciding message's content
                // hides it; one that message was written over shows it
                // already.
                let under = found.as_ref().and_then(|found| found.written).unwrap_or(0);
                let seq = found.as_ref().and_then(|found| found.seq);
                if let (Some(seq), true) = (seq, newest_lost > under.max(undone)) {
                    tx.execute(
                        "INSERT OR REPLACE INTO replica_restore (global_id, seq) VALUES (?1, ?2)",
                        params![global, seq],
                    )?;
                }
                Ok(Vec::new())
            }
        },
    }
}

/// [`reconcile`] for row `local_id` of `kind` after one of this computer's
/// own changes of it turned out impossible to send ([`super::publish`]),
/// under the apply marker, so the capture triggers stay quiet.
pub(crate) fn reconcile_after_send(
    tx: &Connection,
    box_id: &str,
    kind: &str,
    local_id: i64,
) -> rusqlite::Result<Vec<Change>> {
    tx.execute("INSERT INTO replica_applying (applying) VALUES (1)", [])?;
    let changes = reconcile(tx, box_id, table(kind), local_id)?;
    tx.execute("DELETE FROM replica_applying", [])?;
    Ok(changes)
}

/// The change notice for row `local`'s owner, as a local write of its kind
/// reports it.
fn owner_change(tx: &Connection, table: &Table, local: i64) -> rusqlite::Result<Option<Change>> {
    match table.kind {
        "memory" => tx
            .query_row(
                "SELECT level, owner_id FROM memories WHERE id = ?1",
                [local],
                |row| {
                    Ok(Change::Memories {
                        level: row.get(0)?,
                        owner: row.get(1)?,
                    })
                },
            )
            .optional(),
        "observation" => Ok(Some(Change::global_memories())),
        _ => tx
            .query_row(
                "SELECT project_path FROM primers WHERE id = ?1",
                [local],
                |row| Ok(Change::project_memories(&row.get::<_, String>(0)?)),
            )
            .optional(),
    }
}

/// Columns a snapshot carries as plain values.
fn plain(table: &Table) -> Vec<&'static str> {
    table
        .replicated
        .iter()
        .copied()
        .filter(|column| {
            !(table.kind == MEMORIES.kind
                && (LINK_COLUMNS.contains(column)
                    || matches!(*column, "merged_from" | "metadata_json")))
        })
        .collect()
}

/// The local id of memory `global`, if it is here.
fn local_memory(tx: &Connection, global: &str) -> rusqlite::Result<Option<i64>> {
    tx.query_row(
        "SELECT r.local_id FROM replica_ids r JOIN memories m ON m.id = r.local_id
          WHERE r.global_id = ?1 AND r.kind = 'memory' AND r.deleted_at IS NULL",
        [global],
        |row| row.get(0),
    )
    .optional()
}

fn pend(
    tx: &Connection,
    local: i64,
    field: &str,
    target: &str,
    detail: Option<&str>,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT OR IGNORE INTO replica_pending_links (kind, local_id, field, target_global_id, detail)
         VALUES ('memory', ?1, ?2, ?3, ?4)",
        params![local, field, target, detail],
    )?;
    Ok(())
}

/// A memory snapshot's links as local ids: the ones here now, with the
/// rest recorded as pending for row `local`.
struct Links {
    superseded_by: Option<i64>,
    overrides: Option<i64>,
    merged_from: Option<String>,
}

fn links(tx: &Connection, local: i64, snapshot: &Map<String, Value>) -> rusqlite::Result<Links> {
    tx.execute(
        "DELETE FROM replica_pending_links WHERE kind = 'memory' AND local_id = ?1",
        [local],
    )?;
    let single = |column: &str| -> rusqlite::Result<Option<i64>> {
        let Some(target) = snapshot.get(column).and_then(Value::as_str) else {
            return Ok(None);
        };
        let found = local_memory(tx, target)?;
        if found.is_none() {
            pend(tx, local, column, target, None)?;
        }
        Ok(found)
    };
    let superseded_by = single(LINK_COLUMNS[0])?;
    let overrides = single(LINK_COLUMNS[1])?;
    let merged_from = match snapshot.get("merged_from").and_then(Value::as_array) {
        None => None,
        Some(sources) => {
            let mut ids = Vec::new();
            for source in sources.iter().filter_map(Value::as_str) {
                match local_memory(tx, source)? {
                    Some(id) => ids.push(id),
                    None => pend(tx, local, "merged_from", source, None)?,
                }
            }
            ids.sort_unstable();
            ids.dedup();
            Some(serde_json::to_string(&ids).expect("ids serialize"))
        }
    };
    Ok(Links {
        superseded_by,
        overrides,
        merged_from,
    })
}

/// Whether a status keeps a memory live, as the store's unique key counts
/// it ([`crate::context_migrations::LIVE`]).
fn is_live(status: Option<&str>) -> bool {
    matches!(status, None | Some("active" | "permanent"))
}

/// The status column's value a memory snapshot is written with. A live
/// snapshot is written archived at first, so two live rows never hold one
/// fact even for a moment, and [`settle_fact`] then decides which stays.
fn written_status(table: &Table, snapshot: &Map<String, Value>) -> Option<Sql> {
    if table.kind != MEMORIES.kind {
        return None;
    }
    let status = snapshot.get("status").and_then(Value::as_str);
    is_live(status).then(|| Sql::Text("archived".into()))
}

/// After a memory snapshot was written: its own status and successor, as
/// the snapshot gave them, are kept aside while it is written archived
/// ([`written_status`]), for [`settle_fact`] to put back or keep aside.
fn keep_own_state(
    tx: &Connection,
    local: i64,
    snapshot: &Map<String, Value>,
) -> rusqlite::Result<()> {
    let status = snapshot.get("status").and_then(Value::as_str);
    if is_live(status) {
        tx.execute(
            "INSERT INTO replica_derived (local_id, survivor, status, superseded_by)
             SELECT id, NULL, ?2, superseded_by_memory_id FROM memories WHERE id = ?1
             ON CONFLICT (local_id) DO UPDATE SET
                 survivor = NULL, status = excluded.status, superseded_by = excluded.superseded_by",
            params![local, status],
        )?;
    } else {
        tx.execute("DELETE FROM replica_derived WHERE local_id = ?1", [local])?;
    }
    Ok(())
}

/// A new row for an arrival, the message at `seq`. Read counters start as
/// for a fresh row, and an observation's session is empty: both are this
/// computer's own.
fn insert(
    tx: &Connection,
    table: &Table,
    body: &Body,
    snapshot: &Map<String, Value>,
    seq: u64,
) -> rusqlite::Result<i64> {
    let now = now_ms();
    let mut columns: Vec<String> = Vec::new();
    let mut values: Vec<Sql> = Vec::new();
    let status = written_status(table, snapshot);
    for column in plain(table) {
        if let Some(value) = snapshot.get(column) {
            columns.push(column.to_owned());
            values.push(match (&status, column) {
                (Some(status), "status") => status.clone(),
                _ => to_sql(value),
            });
        }
    }
    if status.is_some() && !snapshot.contains_key("status") {
        columns.push("status".into());
        values.push(Sql::Text("archived".into()));
    }
    let extra: &[(&str, Sql)] = match table.kind {
        "memory" => &[
            ("last_seen_at", Sql::Integer(now)),
            ("updated_at", Sql::Integer(now)),
        ],
        "observation" => &[("session_id", Sql::Text(String::new()))],
        _ => &[("updated_at", Sql::Integer(now))],
    };
    for (column, value) in extra {
        columns.push((*column).to_owned());
        values.push(value.clone());
    }
    columns.push("global_id".into());
    values.push(Sql::Text(body.global_id.clone()));
    columns.push("revision".into());
    values.push(Sql::Integer(body.revision.max(1)));
    if table.kind == MEMORIES.kind {
        columns.push("metadata_json".into());
        values.push(
            match merged_metadata(snapshot.get("metadata_json").unwrap_or(&Value::Null), None) {
                Some(text) => Sql::Text(text),
                None => Sql::Null,
            },
        );
    }
    tx.execute(
        &format!(
            "INSERT INTO {} ({}) VALUES ({})",
            table.name,
            columns.join(", "),
            vec!["?"; columns.len()].join(", ")
        ),
        params_from_iter(values),
    )?;
    let local = tx.last_insert_rowid();
    // With the sequence of the message it arrived in, so the fact it holds
    // is decided below as a memory read from the stream ([`settle_fact`]).
    tx.execute(
        "INSERT OR REPLACE INTO replica_ids (kind, global_id, local_id, seq) VALUES (?1, ?2, ?3, ?4)",
        params![table.kind, body.global_id, local, seq as i64],
    )?;
    if table.kind == MEMORIES.kind {
        set_links(tx, local, snapshot)?;
        keep_own_state(tx, local, snapshot)?;
        if let Some(fact) = fact_of(tx, local)? {
            settle_fact(tx, &fact)?;
        }
        let person_edit = note_person_edit(tx, local, body)?;
        if status_before_archive(body).is_some() || person_edit {
            let after = crate::memory_writes::history_snapshot(tx, local)?;
            superseded(tx, local, body, None, after, String::new(), FROM_ANOTHER)?;
        }
    }
    Ok(local)
}

fn set_links(tx: &Connection, local: i64, snapshot: &Map<String, Value>) -> rusqlite::Result<()> {
    let links = links(tx, local, snapshot)?;
    tx.execute(
        "UPDATE memories SET superseded_by_memory_id = ?2, overrides_memory_id = ?3, merged_from = ?4
          WHERE id = ?1",
        params![local, links.superseded_by, links.overrides, links.merged_from],
    )?;
    Ok(())
}

/// Replace row `local`'s replicated fields with an arrival's. Its revision
/// rises past both its own and the message's, so a later change of this
/// computer's own is never sent under a revision already in the stream;
/// a memory's clause evidence goes with it when its text stays.
fn update(
    tx: &Connection,
    table: &Table,
    local: i64,
    body: &Body,
    snapshot: &Map<String, Value>,
    why: &str,
) -> rusqlite::Result<()> {
    let memory = table.kind == MEMORIES.kind;
    let before = if memory {
        crate::memory_writes::history_snapshot(tx, local)?
    } else {
        None
    };
    let fact_before = if memory { fact_of(tx, local)? } else { None };
    let (text_column, old_text, old_question, metadata, old_revision): (
        &str,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
    ) = match table.kind {
        "memory" => tx.query_row(
            "SELECT content, metadata_json, revision FROM memories WHERE id = ?1",
            [local],
            |row| Ok(("content", row.get(0)?, None, row.get(1)?, row.get(2)?)),
        )?,
        "observation" => tx.query_row(
            "SELECT content, revision FROM memory_observations WHERE id = ?1",
            [local],
            |row| Ok(("content", row.get(0)?, None, None, row.get(1)?)),
        )?,
        _ => tx.query_row(
            "SELECT answer, question, revision FROM primers WHERE id = ?1",
            [local],
            |row| Ok(("answer", row.get(0)?, row.get(1)?, None, row.get(2)?)),
        )?,
    };
    let status = written_status(table, snapshot);
    let mut sets: Vec<String> = Vec::new();
    let mut values: Vec<Sql> = Vec::new();
    for column in plain(table) {
        if let Some(value) = snapshot.get(column) {
            values.push(match (&status, column) {
                (Some(status), "status") => status.clone(),
                _ => to_sql(value),
            });
            sets.push(format!("{column} = ?{}", values.len()));
        }
    }
    if let (Some(status), false) = (&status, snapshot.contains_key("status")) {
        values.push(status.clone());
        sets.push(format!("status = ?{}", values.len()));
    }
    values.push(Sql::Integer(body.revision));
    sets.push(format!("revision = MAX(revision + 1, ?{})", values.len()));
    if table.kind != OBSERVATIONS.kind {
        values.push(Sql::Integer(now_ms()));
        sets.push(format!("updated_at = ?{}", values.len()));
    }
    if memory {
        values.push(
            match merged_metadata(
                snapshot.get("metadata_json").unwrap_or(&Value::Null),
                metadata.as_deref(),
            ) {
                Some(text) => Sql::Text(text),
                None => Sql::Null,
            },
        );
        sets.push(format!("metadata_json = ?{}", values.len()));
    }
    values.push(Sql::Integer(local));
    tx.execute(
        &format!(
            "UPDATE {} SET {} WHERE id = ?{}",
            table.name,
            sets.join(", "),
            values.len()
        ),
        params_from_iter(values),
    )?;
    let new_text = snapshot.get(text_column).and_then(Value::as_str);
    let text_changed = new_text.is_some() && new_text != old_text.as_deref();
    match table.kind {
        "memory" => {
            if !text_changed {
                tx.execute(
                    &super::schema::carry_evidence("?1", "?2", "m.revision", "1"),
                    params![local, old_revision],
                )?;
            }
            set_links(tx, local, snapshot)?;
            keep_own_state(tx, local, snapshot)?;
            let fact = fact_of(tx, local)?;
            if let Some(fact) = &fact {
                settle_fact(tx, fact)?;
            }
            if let Some(old) = fact_before.filter(|old| Some(old) != fact.as_ref()) {
                settle_fact(tx, &old)?;
            }
            if text_changed {
                tx.execute(
                    "DELETE FROM memory_embeddings WHERE memory_id = ?1",
                    [local],
                )?;
            }
            let archive_changed = match status_before_archive(body) {
                Some(prior) => {
                    before
                        .as_ref()
                        .is_none_or(|before| before["status"] != "archived")
                        || crate::memory_writes::person::restored_status(tx, local)? != prior
                }
                None => false,
            };
            let person_edit = note_person_edit(tx, local, body)?;
            if text_changed || archive_changed || person_edit {
                let after = crate::memory_writes::history_snapshot(tx, local)?;
                superseded(
                    tx,
                    local,
                    body,
                    before,
                    after,
                    old_text.unwrap_or_default(),
                    why,
                )?;
            }
        }
        "primer" => {
            let question = snapshot.get("question").and_then(Value::as_str);
            if question.is_some() && question != old_question.as_deref() {
                // The question's vector was made from the old text.
                tx.execute(
                    "UPDATE primers SET question_embedding = NULL, question_embedding_model_id = NULL
                      WHERE id = ?1",
                    [local],
                )?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn status_before_archive(body: &Body) -> Option<&str> {
    let status = body.snapshot.as_ref()?.get("status")?.as_str()?;
    body.status_before_archive
        .as_deref()
        .filter(|prior| status == "archived" && matches!(*prior, "active" | "permanent"))
}

/// Keep the revision an arrival changed and any prior status it supplied.
fn superseded(
    tx: &Connection,
    local: i64,
    body: &Body,
    before: Option<Value>,
    after: Option<Value>,
    previous: String,
    why: &str,
) -> rusqlite::Result<()> {
    let revision = before
        .as_ref()
        .and_then(|before| before["revision"].as_i64())
        .unwrap_or(0);
    let after_text = after
        .as_ref()
        .and_then(|after| after["content"].as_str())
        .unwrap_or_default()
        .to_owned();
    let mut after = json!({"version": 1, "snapshot": after});
    if let Some(prior) =
        status_before_archive(body).filter(|_| after["snapshot"]["status"] == "archived")
    {
        after["statusBeforeArchive"] = json!(prior);
    }
    tx.execute(
        "INSERT OR IGNORE INTO memory_history(memory_id, revision, previous_text, after_text,
             before_json, after_json, applied_at, reason, evidence_json, source_ids_json, decision_key)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?10, ?8, '[]', ?9)",
        params![
            local,
            revision,
            previous,
            after_text,
            crate::memory_writes::history_json(&json!({"version": 1, "snapshot": before})),
            crate::memory_writes::history_json(&after),
            now_ms(),
            crate::memory_writes::history_json(&json!({
                "globalId": body.global_id,
                "revision": body.revision,
                "boxId": body.writer.box_id,
            })),
            decision_key(body),
            why,
        ],
    )?;
    Ok(())
}

fn decision_key(body: &Body) -> String {
    format!("replica:{}@{}", body.global_id, body.revision)
}

fn note_person_edit(tx: &Connection, local: i64, body: &Body) -> rusqlite::Result<bool> {
    if body.person_edited == Some(true) {
        return mc_db::keeper_protect::record_replica_edit(
            tx,
            local,
            &body.global_id,
            body.revision,
            &body.writer.box_id,
        );
    }
    Ok(false)
}

fn retain_person_edit(
    tx: &Connection,
    body: &Body,
    changes: &mut Vec<Change>,
) -> rusqlite::Result<()> {
    if body.kind != MEMORIES.kind || body.change == "delete" || body.person_edited != Some(true) {
        return Ok(());
    }
    let Some(local) = local_memory(tx, &body.global_id)? else {
        return Ok(());
    };
    if note_person_edit(tx, local, body)? {
        if let Some(change) =
            owner_change(tx, &MEMORIES, local)?.filter(|change| !changes.contains(change))
        {
            changes.push(change);
        }
    }
    Ok(())
}

/// A text-free journal entry for an applied memory arrival, so the change
/// counts as a memory write for the memory-changed wake's revision.
fn journal(
    tx: &Connection,
    local: i64,
    body: &Body,
    seq: u64,
    operation: &str,
) -> rusqlite::Result<()> {
    let owner: Option<String> = tx
        .query_row(
            "SELECT owner_id FROM memories WHERE id = ?1",
            [local],
            |row| row.get(0),
        )
        .optional()?;
    journal_for(
        tx,
        owner.as_deref().unwrap_or_default(),
        local,
        body,
        seq,
        operation,
    )
}

fn journal_for(
    tx: &Connection,
    owner: &str,
    local: i64,
    body: &Body,
    seq: u64,
    operation: &str,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT OR IGNORE INTO memory_journal (project_path, decision_key, operation, receipt_json, applied_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            owner,
            format!("{}:{seq}", decision_key(body)),
            operation,
            json!({
                "state": "applied",
                "from": "another computer",
                "boxId": body.writer.box_id,
                "globalId": body.global_id,
                "revision": body.revision,
                "change": body.change,
                "memoryId": local,
            })
            .to_string(),
            now_ms(),
        ],
    )?;
    Ok(())
}

/// A memory snapshot's child rows: its file mappings and the memories it
/// replaced replace this computer's; its conflicts are added.
fn children(tx: &Connection, local: i64, snapshot: &Map<String, Value>) -> rusqlite::Result<()> {
    if let Some(files) = snapshot.get("files").and_then(Value::as_array) {
        tx.execute(
            "DELETE FROM memory_verifications WHERE memory_id = ?1",
            [local],
        )?;
        for file in files {
            tx.execute(
                "INSERT OR REPLACE INTO memory_verifications
                     (memory_id, file_path, verified_at, mapped_at, mapping_origin)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    local,
                    file["file_path"].as_str().unwrap_or_default(),
                    file["verified_at"].as_i64().unwrap_or(0),
                    file["mapped_at"].as_i64().unwrap_or(0),
                    file["mapping_origin"].as_str().unwrap_or("mapper"),
                ],
            )?;
        }
    }
    if let Some(sources) = snapshot.get("supersedes").and_then(Value::as_array) {
        tx.execute(
            "DELETE FROM memory_successor_links WHERE successor_id = ?1",
            [local],
        )?;
        for link in sources {
            let (Some(source), key) = (link["source"].as_str(), link["decision_key"].as_str())
            else {
                continue;
            };
            let key = key.unwrap_or_default();
            match local_memory(tx, source)? {
                Some(source) => successor(tx, source, local, key)?,
                None => pend(tx, local, "supersedes", source, Some(key))?,
            }
        }
    }
    if let Some(conflicts) = snapshot.get("conflicts").and_then(Value::as_array) {
        for link in conflicts {
            let (Some(other), key) = (link["other"].as_str(), link["decision_key"].as_str()) else {
                continue;
            };
            let key = key.unwrap_or_default();
            match local_memory(tx, other)? {
                Some(other) => conflict(tx, local, other, key)?,
                None => pend(tx, local, "conflicts", other, Some(key))?,
            }
        }
    }
    Ok(())
}

fn successor(tx: &Connection, source: i64, successor: i64, key: &str) -> rusqlite::Result<()> {
    if source != successor {
        tx.execute(
            "INSERT OR IGNORE INTO memory_successor_links (source_id, successor_id, decision_key)
             VALUES (?1, ?2, ?3)",
            params![source, successor, key],
        )?;
    }
    Ok(())
}

fn conflict(tx: &Connection, one: i64, other: i64, key: &str) -> rusqlite::Result<()> {
    if one != other {
        tx.execute(
            "INSERT OR IGNORE INTO memory_conflict_links (left_id, right_id, decision_key)
             VALUES (?1, ?2, ?3)",
            params![one.min(other), one.max(other), key],
        )?;
    }
    Ok(())
}

/// Make the links that waited for `global`, now that it names `target`. A
/// memory archived because another holds its fact keeps the successor it
/// waited for aside, as its own, until it is live again.
///
/// A link waits with the arrival that named it. While a change of this
/// computer's own written over that arrival is still to come back from the
/// stream, the row shows that change, which sends the link as none, so the
/// link keeps waiting: it is dropped once the own change decides the row,
/// and named again by the arrival that decides it otherwise.
fn resolve_pending(tx: &Connection, global: &str, target: i64) -> rusqlite::Result<()> {
    let waiting: Vec<(i64, String, Option<String>)> = tx
        .prepare(
            "SELECT local_id, field, detail FROM replica_pending_links
              WHERE target_global_id = ?1 AND kind = 'memory'",
        )?
        .query_map([global], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (local, field, detail) in waiting {
        if exists(tx, &MEMORIES, local)? && !own_changes(tx, &MEMORIES, local)?.is_empty() {
            continue;
        }
        tx.execute(
            "DELETE FROM replica_pending_links
              WHERE target_global_id = ?1 AND kind = 'memory' AND local_id = ?2 AND field = ?3",
            params![global, local, field],
        )?;
        if !exists(tx, &MEMORIES, local)? || !exists(tx, &MEMORIES, target)? {
            continue;
        }
        let key = detail.as_deref().unwrap_or_default();
        match field.as_str() {
            "superseded_by_memory_id" => {
                let aside = tx.execute(
                    "UPDATE replica_derived SET superseded_by = ?2 WHERE local_id = ?1",
                    params![local, target],
                )?;
                if aside == 0 {
                    tx.execute(
                        "UPDATE memories SET superseded_by_memory_id = ?2 WHERE id = ?1",
                        params![local, target],
                    )?;
                }
            }
            "overrides_memory_id" => {
                tx.execute(
                    "UPDATE memories SET overrides_memory_id = ?2 WHERE id = ?1",
                    params![local, target],
                )?;
            }
            "merged_from" => {
                let merged: Option<String> = tx.query_row(
                    "SELECT merged_from FROM memories WHERE id = ?1",
                    [local],
                    |row| row.get(0),
                )?;
                let mut ids: Vec<i64> = merged
                    .as_deref()
                    .and_then(|text| serde_json::from_str::<Vec<Value>>(text).ok())
                    .unwrap_or_default()
                    .iter()
                    .filter_map(Value::as_i64)
                    .collect();
                ids.push(target);
                ids.sort_unstable();
                ids.dedup();
                tx.execute(
                    "UPDATE memories SET merged_from = ?2 WHERE id = ?1",
                    params![local, serde_json::to_string(&ids).expect("ids serialize")],
                )?;
            }
            "supersedes" => successor(tx, target, local, key)?,
            "conflicts" => conflict(tx, local, target, key)?,
            _ => {}
        }
    }
    Ok(())
}

/// Delete row `local` for a tombstone, as the person's delete does, and
/// mark its global id deleted. This computer's own sends of the row stay in
/// the outbox until the stream delivers them back, so it knows them.
fn tombstone(
    tx: &Transaction,
    table: &Table,
    body: &Body,
    subject: &str,
    local: Option<i64>,
) -> rusqlite::Result<Vec<Change>> {
    let now = now_ms();
    let (level, owner) = subject_owner(subject);
    let mut changes = Vec::new();
    if let Some(local) = local {
        changes.extend(owner_change(tx, table, local)?);
        match table.kind {
            "memory" => {
                let owner: String = tx.query_row(
                    "SELECT owner_id FROM memories WHERE id = ?1",
                    [local],
                    |row| row.get(0),
                )?;
                let fact = fact_of(tx, local)?;
                crate::memory_writes::person::purge_replica_tombstone(tx, local)?;
                tx.execute("DELETE FROM replica_derived WHERE local_id = ?1", [local])?;
                survivor_gone(tx, local)?;
                if let Some(fact) = fact {
                    settle_fact(tx, &fact)?;
                }
                journal_for(tx, &owner, local, body, 0, "replica_delete")?;
            }
            _ => {
                tx.execute(
                    &format!("DELETE FROM {} WHERE id = ?1", table.name),
                    [local],
                )?;
            }
        }
        tx.execute(
            "DELETE FROM replica_outbox
              WHERE kind = ?1 AND local_id = ?2 AND state NOT IN ('sending', 'published')",
            params![table.kind, local],
        )?;
        tx.execute(
            "DELETE FROM replica_pending_links WHERE kind = ?1 AND local_id = ?2",
            params![table.kind, local],
        )?;
    }
    tx.execute(
        "INSERT INTO replica_ids (kind, global_id, local_id, deleted_at, level, owner, subject)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT (global_id) DO UPDATE SET deleted_at = excluded.deleted_at,
             level = excluded.level, owner = excluded.owner, subject = excluded.subject",
        params![
            table.kind,
            body.global_id,
            local,
            now,
            level,
            owner,
            subject
        ],
    )?;
    tx.execute(
        "DELETE FROM replica_pending_links WHERE target_global_id = ?1",
        [&body.global_id],
    )?;
    for gone in [
        "replica_passed",
        "replica_restore",
        "replica_fences",
        "replica_applied",
    ] {
        tx.execute(
            &format!("DELETE FROM {gone} WHERE global_id = ?1"),
            [&body.global_id],
        )?;
    }
    Ok(changes)
}

/// The fact a memory holds, as the store's unique key counts it: its
/// level, owner, category and normalized text.
#[derive(Debug, PartialEq, Eq)]
struct Fact {
    level: String,
    owner: String,
    category: String,
    hash: String,
}

fn fact_of(tx: &Connection, local: i64) -> rusqlite::Result<Option<Fact>> {
    tx.query_row(
        "SELECT level, owner_id, category, normalized_hash FROM memories WHERE id = ?1",
        [local],
        |row| {
            Ok(Fact {
                level: row.get(0)?,
                owner: row.get(1)?,
                category: row.get(2)?,
                hash: row.get(3)?,
            })
        },
    )
    .optional()
}

/// One memory holding a fact, live by its own state.
struct Holder {
    id: i64,
    /// Its global id, once a message of it was read from the stream here:
    /// `None` for a memory that only has an id given to it here, which no
    /// other computer may ever hold (one too large to send, or one never
    /// sent yet).
    global: Option<String>,
    /// Live as the row stands, not archived here for another row.
    live_here: bool,
    /// Archived here for another row, its own state kept aside.
    aside: bool,
}

/// Leave one live memory for `fact`: of the memories whose own state holds
/// it live, the one with the lowest global id; a memory never read from the
/// stream here loses to any that was (once its own message comes back, it
/// decides again, [`settled`]), as every other computer holds only those.
/// The others are archived, superseded by it, with their own
/// state kept aside to be sent and put back if the fact frees up. Every
/// computer derives the same from the ids, so nothing of it is sent.
/// Losers are archived before the survivor is made live, so the store's
/// unique key never sees two. Returns whether anything changed.
fn settle_fact(tx: &Connection, fact: &Fact) -> rusqlite::Result<bool> {
    // Each memory holding the fact: its id, its global id when the stream
    // decided its row here, its status, whether its own state is kept
    // aside, and that own status.
    type Row = (i64, Option<String>, Option<String>, bool, Option<String>);
    let rows: Vec<Row> = tx
        .prepare(
            "SELECT m.id, CASE WHEN r.seq IS NOT NULL THEN m.global_id END, m.status,
                    d.local_id IS NOT NULL, d.status
               FROM memories m LEFT JOIN replica_derived d ON d.local_id = m.id
                    LEFT JOIN replica_ids r ON r.global_id = m.global_id
              WHERE m.level = ?1 AND m.owner_id = ?2 AND m.category = ?3 AND m.normalized_hash = ?4
              ORDER BY m.id",
        )?
        .query_map(
            params![fact.level, fact.owner, fact.category, fact.hash],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )?
        .collect::<rusqlite::Result<_>>()?;
    let mut changed = false;
    let mut holders = Vec::new();
    for (id, global, status, aside, own_status) in rows {
        let own = if aside {
            own_status.as_deref()
        } else {
            status.as_deref()
        };
        if is_live(own) {
            holders.push(Holder {
                id,
                global,
                live_here: !aside && is_live(status.as_deref()),
                aside,
            });
        } else if aside {
            // Its own state no longer holds the fact: nothing to keep aside.
            changed |= put_back(tx, id)?;
        }
    }
    let survivor = holders
        .iter()
        .filter(|holder| holder.global.is_some())
        .min_by(|a, b| a.global.cmp(&b.global))
        .or_else(|| holders.iter().find(|holder| holder.live_here))
        .or_else(|| holders.first())
        .map(|holder| holder.id);
    let Some(survivor) = survivor else {
        return Ok(changed);
    };
    for holder in holders.iter().filter(|holder| holder.id != survivor) {
        changed |= set_aside(tx, holder.id, survivor)?;
    }
    if holders
        .iter()
        .any(|holder| holder.id == survivor && holder.aside)
    {
        changed |= put_back(tx, survivor)?;
    }
    Ok(changed)
}

/// Archive memory `id` for `survivor`, keeping its own state aside.
fn set_aside(tx: &Connection, id: i64, survivor: i64) -> rusqlite::Result<bool> {
    tx.execute(
        "INSERT INTO replica_derived (local_id, survivor, status, superseded_by)
         SELECT id, ?2, status, superseded_by_memory_id FROM memories WHERE id = ?1
         ON CONFLICT (local_id) DO UPDATE SET survivor = excluded.survivor",
        params![id, survivor],
    )?;
    let changed = tx.execute(
        "UPDATE memories SET status = 'archived', superseded_by_memory_id = ?2
          WHERE id = ?1 AND (status IS NOT 'archived' OR superseded_by_memory_id IS NOT ?2)",
        params![id, survivor],
    )?;
    Ok(changed > 0)
}

/// Give memory `id` back its own status and successor.
fn put_back(tx: &Connection, id: i64) -> rusqlite::Result<bool> {
    let changed = tx.execute(
        "UPDATE memories
            SET status = (SELECT status FROM replica_derived WHERE local_id = ?1),
                superseded_by_memory_id =
                    (SELECT superseded_by FROM replica_derived WHERE local_id = ?1)
          WHERE id = ?1 AND EXISTS (SELECT 1 FROM replica_derived WHERE local_id = ?1)",
        [id],
    )?;
    tx.execute("DELETE FROM replica_derived WHERE local_id = ?1", [id])?;
    Ok(changed > 0)
}

/// Memory `local` is gone or holds another fact now: the facts of the
/// memories archived for it are decided again. Returns whether anything
/// changed.
fn survivor_gone(tx: &Connection, local: i64) -> rusqlite::Result<bool> {
    let aside: Vec<i64> = tx
        .prepare("SELECT local_id FROM replica_derived WHERE survivor = ?1")?
        .query_map([local], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut changed = false;
    for id in aside {
        if let Some(fact) = fact_of(tx, id)? {
            changed |= settle_fact(tx, &fact)?;
        }
    }
    Ok(changed)
}

/// [`survivor_gone`] for memory `local`, deleted here: the change notices
/// of the memories its delete put back are returned, to be reported.
fn survivor_deleted(tx: &Connection, local: i64) -> rusqlite::Result<Vec<Change>> {
    let aside: Vec<i64> = tx
        .prepare("SELECT local_id FROM replica_derived WHERE survivor = ?1")?
        .query_map([local], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if !survivor_gone(tx, local)? {
        return Ok(Vec::new());
    }
    let mut changes = Vec::new();
    for id in aside {
        changes.extend(owner_change(tx, &MEMORIES, id)?);
    }
    changes.dedup();
    Ok(changes)
}

/// Memory `local` was deleted here before any change of it was sent, so no
/// tombstone of it goes out and none comes back ([`super::publish`]): the
/// memories archived here because it held their fact are decided again
/// now, under the apply marker, so the capture triggers stay quiet. No
/// other computer ever held it, so none of them archived anything for it.
pub(crate) fn unsent_survivor_gone(tx: &Connection, local: i64) -> rusqlite::Result<Vec<Change>> {
    tx.execute("INSERT INTO replica_applying (applying) VALUES (1)", [])?;
    let changes = survivor_deleted(tx, local)?;
    tx.execute("DELETE FROM replica_applying", [])?;
    Ok(changes)
}

/// The revision row `local` of `table`, global id `global`, is sent at to a
/// stream made anew, read before the old stream's order is forgotten.
///
/// It is the revision the old stream decided the row at, not the row's
/// own revision here: a computer raises its own revision with nothing
/// replicated changed (a fact seen again), or past the deciding one when it
/// applies an arrival, and a computer that missed a change of the row would
/// otherwise send its older copy above that change. Only a change of this
/// computer's own that the old stream never brought back, and that would
/// still have decided the row once it landed, goes above the deciding
/// revision: at its own revision, and at least one above, since on the
/// old stream it would have landed after the deciding message. A row the
/// old stream never decided is sent at its own revision.
pub(crate) fn resend_revision(
    tx: &Connection,
    table: &Table,
    local: i64,
    global: &str,
) -> rusqlite::Result<i64> {
    let deciding = known(tx, global)?.and_then(|found| found.revision);
    let fence = match local_role(tx, table, local)? {
        Some(role) => fence_of(tx, global, &role)?,
        None => None,
    };
    let ahead = own_changes(tx, table, local)?
        .iter()
        .filter(|own| can_win(own, deciding.unwrap_or(0), fence))
        .map(|own| own.revision)
        .max();
    Ok(match (ahead, deciding) {
        (Some(own), Some(deciding)) => own.max(deciding + 1),
        (Some(own), None) => own,
        (None, Some(deciding)) => deciding,
        (None, None) => tx.query_row(
            &format!("SELECT revision FROM {} WHERE id = ?1", table.name),
            [local],
            |row| row.get(0),
        )?,
    })
}
