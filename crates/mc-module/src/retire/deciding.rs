//! How a round deletes the chats it found listed twice: hold every one of
//! them first, then look for every holder of each chat id, then decide them
//! in bounded store transactions, and only then delete them one by one.
//!
//! The order matters. While one chat of a round is deleted (seconds for a
//! long one), nothing may install another holder of a later chat id of the
//! same round: each is held in the Gate before the first row of any goes,
//! and marked closed in the store before it, so a move's activate and the
//! offline `ck-mc move-in` command (both write through a re-keying plan,
//! [`crate::move_batches`], which checks the closed state inside each of
//! its writes) are refused.
//!
//! The look for holders reads whole tables a page at a time, so it never
//! runs inside a write transaction. Before deciding each batch, re-read the
//! session store's holders and the move journal's activated imports. Each decision
//! transaction re-checks the unfinished re-keying plans naming the id, the
//! count of plan writes (a plan that started and finished during the look
//! moves it), and the chat's own record. Once the Gate holds a chat id, nothing
//! in this process adds a row of it, and another process re-keys rows only
//! through a plan ([`crate::move_batches`]), which the count sees.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rusqlite::Connection;

use super::holders::{harness_tables, table_harnesses, uncovered, Holders};
use super::listing::{RetiredChat, RetiredChats};
use super::{decide, engram_ref, on_writer, round, rows, Done, Host, Retire};
use crate::agent_data::gate::Retired;
use crate::agent_data::journal::{Import, Imports};

/// Bound the writer hold well below 100 ms. In an optimized build, the
/// longest transaction at this cap took 9.11 ms in a fixture with rounds of
/// 515 and 5,000 chats (52,000 memories, 30,000 stamped sessions, two million
/// search rows).
pub(crate) const DECISION_CHATS: usize = 32;

/// Why a chat Entorhinal lists was left stored at its decision: a holder of
/// its chat id here is not covered by the list.
pub(crate) const HOLDER_NOT_LISTED: &str = "holder_not_listed";
/// ... or an unfinished re-keying plan names its chat id.
pub(crate) const MOVE_UNFINISHED: &str = "move_unfinished";

/// A chat a round found listed in two reads a minute apart, every
/// condition met in both.
#[derive(Clone, Debug)]
pub(crate) struct Due {
    pub session: String,
    pub agent: String,
    /// The two reads' entries for the chat id.
    pub first: Vec<RetiredChat>,
    pub second: Vec<RetiredChat>,
}

/// A chat to decide in a decision transaction.
pub(crate) struct ToMark {
    pub session: String,
    pub agent: String,
    /// The agents the list's entries for it name: every record of who
    /// started it must name one of them.
    pub named: BTreeSet<String>,
    /// Its `(runner, harness)` holders in `sessions.db`: Engram is asked to
    /// discard this module's stream for each once it is deleted.
    pub holders: Vec<(String, String)>,
}

/// A committed decision paired with the agent named for that chat.
pub(super) struct Marked {
    session: String,
    agent: String,
    done: Done,
    harnesses: BTreeSet<String>,
}

/// Decide `chats` in one transaction: each is left stored when a store is
/// not one this build fully knows (`sessions_unknown` are `sessions.db`'s
/// tables it does not know), when an unfinished re-keying plan names its
/// id, or when a record of who started it names an agent the list does not;
/// otherwise it is marked `deleting`, which raises the fence and closes its
/// id in the store, and its Engram discards are recorded. When `epoch` is
/// given and plans wrote since it was read, nothing is decided (every chat
/// comes back [`Done::Later`]).
#[cfg(test)]
pub(crate) fn mark(
    conn: &mut Connection,
    chats: Vec<ToMark>,
    sessions_unknown: &[String],
    epoch: Option<i64>,
    now: i64,
) -> Result<Vec<(String, Done)>, String> {
    let records =
        super::move_records::MoveRecords::read(conn).map_err(|error| error.to_string())?;
    mark_with_move_records(
        conn,
        chats,
        sessions_unknown,
        epoch,
        now,
        &records,
        &BTreeMap::new(),
    )
}

fn mark_with_move_records(
    conn: &mut Connection,
    chats: Vec<ToMark>,
    sessions_unknown: &[String],
    epoch: Option<i64>,
    now: i64,
    move_records: &super::move_records::MoveRecords,
    source_harnesses: &BTreeMap<String, BTreeSet<String>>,
) -> Result<Vec<(String, Done)>, String> {
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    if let Some(epoch) = epoch {
        if rows::plan_epoch(&tx).map_err(|e| e.to_string())? != epoch {
            return Ok(chats
                .into_iter()
                .map(|chat| (chat.session, Done::Later))
                .collect());
        }
    }
    let unknown = !decide::unknown_tables(&tx)
        .map_err(|e| e.to_string())?
        .is_empty()
        || !sessions_unknown.is_empty();
    let mut decided = Vec::new();
    for chat in chats {
        let records = rows::stamps(&tx, &chat.session).map_err(|e| e.to_string())?;
        let reason = if unknown {
            Some(decide::STORE_NOT_KNOWN)
        } else if !rows::unfinished_plans(&tx, &chat.session)
            .map_err(|e| e.to_string())?
            .is_empty()
            || move_records.unfinished_keys(&chat.session).next().is_some()
            || super::move_records::source_is_applying(
                &tx,
                &chat.session,
                source_harnesses
                    .get(&chat.session)
                    .into_iter()
                    .flatten()
                    .map(String::as_str)
                    .chain(chat.holders.iter().map(|(_, harness)| harness.as_str()))
                    .chain(records.iter().map(|(_, harness, _)| harness.as_str())),
            )
            .map_err(|error| error.to_string())?
        {
            Some(MOVE_UNFINISHED)
        } else if records
            .iter()
            .any(|(_, _, started)| !chat.named.contains(started))
        {
            Some(round::RECORD_DISAGREES)
        } else {
            None
        };
        if let Some(reason) = reason {
            rows::leave_stored(&tx, &chat.session, &chat.agent, reason, now)
                .map_err(|e| e.to_string())?;
            decided.push((chat.session, Done::LeftStored(reason)));
            continue;
        }
        rows::begin_delete(&tx, &chat.session, &chat.agent, now).map_err(|e| e.to_string())?;
        // Engram is asked to discard this module's stream in every session
        // the chat was held in, once it is deleted ([`Retire::discard_pending`]).
        let refs: BTreeSet<String> = chat
            .holders
            .iter()
            .map(|(runner, harness)| engram_ref(runner, harness, &chat.session))
            .chain(
                records
                    .iter()
                    .map(|(runner, harness, _)| engram_ref(runner, harness, &chat.session)),
            )
            .collect();
        let refs: Vec<String> = refs.into_iter().collect();
        rows::record_discards(&tx, &chat.session, &refs).map_err(|e| e.to_string())?;
        decided.push((chat.session, Done::Deleted));
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(decided)
}

/// The activated imports of the move journal, or why they can't be known
/// now.
enum Journal {
    Read(Vec<Import>),
    /// A change is being written: decide later.
    Busy,
    Unreadable(String),
}

fn journal(imports: Imports) -> Journal {
    match imports {
        Imports::Read(imports) => Journal::Read(imports),
        Imports::Busy => Journal::Busy,
        Imports::Unreadable(why) => Journal::Unreadable(why),
    }
}

fn of_chat(imports: &[Import], session: &str) -> Vec<Import> {
    imports
        .iter()
        .filter(|import| import.session == session)
        .cloned()
        .collect()
}

impl<L: RetiredChats, H: Host> Retire<L, H> {
    /// Every holder of chat id `session` found here. The `context.db` part
    /// reads each table on its own writer job, a page at a time where the
    /// table has no index on the chat id, so other writes are not held up
    /// for the whole look.
    pub(crate) async fn holders(
        &self,
        session: &str,
        imports: &[Import],
    ) -> Result<Holders, String> {
        let tables = on_writer(&self.host, |conn| {
            harness_tables(conn).map_err(|e| e.to_string())
        })
        .await?;
        let mut context = BTreeSet::new();
        for table in tables {
            let owned = session.to_owned();
            context.extend(
                on_writer(&self.host, move |conn| {
                    table_harnesses(conn, &table, &owned).map_err(|e| e.to_string())
                })
                .await?,
            );
        }
        Ok(Holders {
            context,
            sessions: self.host.holders(session)?,
            imports: of_chat(imports, session),
        })
    }

    /// Delete the chats a round found listed twice ([`super::round`]), in
    /// the order this module describes. Returns whether one waits for a
    /// later round because a hold, a store or journal read, or a decision
    /// transaction could not complete its decision.
    #[cfg(test)]
    pub(crate) async fn delete_round(self: &Arc<Self>, due: Vec<Due>) -> bool {
        let search_owners = Arc::new(super::delete::SearchOwnerWarnings::default());
        let waiting = self.delete_round_observing(due, &search_owners).await;
        search_owners.log();
        waiting
    }

    pub(crate) async fn delete_round_observing(
        self: &Arc<Self>,
        due: Vec<Due>,
        search_owners: &Arc<super::delete::SearchOwnerWarnings>,
    ) -> bool {
        let mut waiting = false;
        // 1. Hold every chat of the round before anything is read or deleted.
        let mut held = Vec::new();
        for chat in due {
            if !self.host.hold_deciding(&chat.session) {
                self.forget_move_wait(&chat.session);
                waiting = true;
                continue;
            }
            if self.host.frozen(&chat.session) {
                self.host.release(&chat.session);
                if self
                    .move_wait_logged
                    .lock()
                    .expect("retire move waits")
                    .insert(chat.session.clone())
                {
                    tracing::info!(agent = %chat.agent, session = %chat.session, "ck-mc: retire: a move holds a retired agent's chat; it is dealt with at a later check");
                }
                waiting = true;
                continue;
            }
            self.forget_move_wait(&chat.session);
            held.push(chat);
        }
        if held.is_empty() {
            return waiting;
        }
        let release_all = |held: &[Due]| {
            for chat in held {
                self.host.release(&chat.session);
            }
        };
        // 2. Drain the work already admitted for each.
        for chat in &held {
            self.host.stop(&chat.session).await;
        }
        // 3. Every holder of each chat id, by plain reads.
        let epoch = match on_writer(&self.host, |conn| {
            rows::plan_epoch(conn).map_err(|e| e.to_string())
        })
        .await
        {
            Ok(epoch) => epoch,
            Err(error) => {
                release_all(&held);
                tracing::warn!(%error, "ck-mc: retire: reading the store failed before a decision; the chats are decided at a later check");
                return true;
            }
        };
        let imports = match journal(self.host.imports()) {
            Journal::Read(imports) => imports,
            Journal::Busy => {
                release_all(&held);
                return true;
            }
            Journal::Unreadable(why) => {
                release_all(&held);
                tracing::warn!(reason = %why, "ck-mc: retire: the move journal could not be read, so the holders of a retired agent's chats are not known; nothing is deleted until it can be read");
                return true;
            }
        };
        let mut checked: Vec<(Due, Holders)> = Vec::new();
        for chat in held {
            match self.holders(&chat.session, &imports).await {
                Ok(holders) => {
                    if self.covered(&chat, &holders).await {
                        checked.push((chat, holders));
                    }
                }
                Err(error) => {
                    self.host.release(&chat.session);
                    self.forget_sighting(&chat.session);
                    waiting = true;
                    tracing::warn!(agent = %chat.agent, session = %chat.session, %error, "ck-mc: retire: the holders of a retired agent's chat could not be read; it is tried again at the next check");
                }
            }
        }
        if checked.is_empty() {
            return waiting;
        }
        // A previous build could start a move without adding it to the
        // retire index. Scan the move families before deciding any chat not
        // already held by the index; the decision rechecks the plan epoch.
        let ids: Vec<_> = checked
            .iter()
            .map(|(chat, _)| chat.session.clone())
            .collect();
        let records = match on_writer(&self.host, move |conn| {
            for id in ids {
                if rows::unfinished_plans(conn, &id)
                    .map_err(|error| error.to_string())?
                    .is_empty()
                {
                    return super::move_records::MoveRecords::read(conn)
                        .map(Arc::new)
                        .map_err(|error| error.to_string());
                }
            }
            Ok(Arc::default())
        })
        .await
        {
            Ok(records) => records,
            Err(error) => {
                for (chat, _) in checked {
                    self.host.release(&chat.session);
                }
                tracing::warn!(%error, "ck-mc: retire: reading move records failed before a decision; the chats are decided at a later check");
                return true;
            }
        };
        // 4. Re-read what could have changed since the look began, then
        // decide them in bounded transactions before starting any deletes.
        let (marked, deferred) = self
            .mark_batches(checked, epoch, Arc::clone(&records))
            .await;
        waiting |= deferred;
        // Every chat to delete is now closed in the Gate and in the store.
        // 5. Delete them, one by one.
        if !marked.iter().any(|chat| chat.done == Done::Deleted) {
            return waiting;
        }
        let move_records = Ok(records);
        let mut finished = false;
        for Marked {
            session,
            agent,
            done,
            harnesses,
        } in marked
        {
            if done != Done::Deleted {
                continue;
            }
            self.forget_sighting(&session);
            match self
                .finish_counting_with_harnesses(
                    &agent,
                    &session,
                    &move_records,
                    Some(harnesses),
                    search_owners,
                )
                .await
            {
                Ok(()) => finished = true,
                Err(error) => {
                    tracing::warn!(agent = %agent, session = %session, %error, "ck-mc: retire: a retired agent's chat could not be deleted to the end; it is finished at a later check");
                }
            }
        }
        // 6. Empty the stores' write-ahead logs of the deleted chats' pages.
        if finished {
            self.reset_logs().await;
        }
        waiting
    }

    /// Decide held, checked chats a batch at a time. Return the committed
    /// decisions and whether any chat still needs a decision in a later round.
    pub(super) async fn mark_batches(
        &self,
        checked: Vec<(Due, Holders)>,
        epoch: i64,
        move_records: Arc<super::move_records::MoveRecords>,
    ) -> (Vec<Marked>, bool) {
        let mut waiting = false;
        let mut pending = checked.into_iter();
        let mut marked = Vec::new();
        while !pending.as_slice().is_empty() {
            // A writer could have added holders while an earlier batch was
            // being decided. Re-read the other stores for this batch only.
            let imports = match journal(self.host.imports()) {
                Journal::Read(imports) => imports,
                Journal::Busy | Journal::Unreadable(_) => {
                    waiting = true;
                    break;
                }
            };
            let sessions_unknown = match self.host.unknown_session_tables() {
                Ok(unknown) => unknown,
                Err(error) => vec![format!("(could not be read: {error})")],
            };
            let mut marking = Vec::new();
            let mut agents = Vec::new();
            let mut source_harnesses = BTreeMap::new();
            for (chat, mut holders) in pending.by_ref().take(DECISION_CHATS) {
                match self.host.holders(&chat.session) {
                    Ok(sessions) => holders.sessions = sessions,
                    Err(error) => {
                        self.host.release(&chat.session);
                        waiting = true;
                        tracing::warn!(session = %chat.session, %error, "ck-mc: retire: the session store could not be read before a decision; the chat is decided at a later check");
                        continue;
                    }
                }
                holders.imports = of_chat(&imports, &chat.session);
                if !self.covered(&chat, &holders).await {
                    continue;
                }
                let harnesses = holders.harnesses();
                let mut candidates = harnesses.clone();
                // A move may already have taken all the rows under its old
                // name. An opened binding still tells us that name's harness.
                candidates.extend(
                    chat.first
                        .iter()
                        .chain(&chat.second)
                        .filter(|entry| {
                            entry.opened_here
                                && entry.session.as_deref() == Some(chat.session.as_str())
                        })
                        .filter_map(|entry| entry.harness.clone()),
                );
                source_harnesses.insert(chat.session.clone(), candidates);
                agents.push((chat.session.clone(), chat.agent.clone(), harnesses));
                marking.push(ToMark {
                    session: chat.session,
                    agent: chat.agent,
                    named: round::named(&chat.first)
                        .into_iter()
                        .chain(round::named(&chat.second))
                        .collect(),
                    holders: holders.sessions,
                });
            }
            if marking.is_empty() {
                continue;
            }
            let now = super::now_ms();
            let batch_moves = Arc::clone(&move_records);
            let result = on_writer(&self.host, move |conn| {
                mark_with_move_records(
                    conn,
                    marking,
                    &sessions_unknown,
                    Some(epoch),
                    now,
                    &batch_moves,
                    &source_harnesses,
                )
            })
            .await;
            let batch = match result {
                Ok(batch) if batch.iter().all(|(_, done)| *done != Done::Later) => Some(batch),
                Ok(_) => None,
                Err(error) => {
                    tracing::warn!(%error, "ck-mc: retire: deciding a round's chats failed; they are decided at a later check");
                    None
                }
            };
            let Some(batch) = batch else {
                waiting = true;
                for (session, _, _) in agents {
                    self.host.release(&session);
                }
                break;
            };
            for ((session, done), (_, agent, harnesses)) in batch.into_iter().zip(agents) {
                match done {
                    Done::Deleted => self.host.hold(&session, Retired::Deleting),
                    Done::LeftStored(reason) => {
                        self.host.release(&session);
                        self.forget_sighting(&session);
                        tracing::info!(agent = %agent, session = %session, reason = %reason, "ck-mc: retire: a retired agent's chat was left stored, whole: a condition of its delete does not hold");
                    }
                    Done::Later => unreachable!("a deferred batch is not committed"),
                }
                marked.push(Marked {
                    session,
                    agent,
                    done,
                    harnesses,
                });
            }
        }
        // A failed batch has already released its own chats. Release every
        // chat we did not reach, leaving the committed batches held.
        for (chat, _) in pending {
            self.host.release(&chat.session);
        }
        (marked, waiting)
    }

    /// Whether every holder of the chat is covered by both reads. When one
    /// is not, the chat is released, its sighting forgotten and it is
    /// recorded as left stored ([`HOLDER_NOT_LISTED`]); a later round
    /// decides it again, since its cause can go away.
    async fn covered(&self, chat: &Due, holders: &Holders) -> bool {
        let mut missing = uncovered(&chat.session, holders, &chat.first);
        for one in uncovered(&chat.session, holders, &chat.second) {
            if !missing.contains(&one) {
                missing.push(one);
            }
        }
        if missing.is_empty() {
            return true;
        }
        self.host.release(&chat.session);
        self.forget_sighting(&chat.session);
        self.record_left_stored(&chat.session, &chat.agent, HOLDER_NOT_LISTED)
            .await;
        tracing::info!(agent = %chat.agent, session = %chat.session, holders = %missing.join("; "), "ck-mc: retire: a retired agent's chat id has a holder here that Entorhinal's list does not cover; it is left stored, whole");
        false
    }
}
