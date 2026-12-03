//! One round of the retire: read Entorhinal's list of retired agents'
//! chats and decide, chat id by chat id, what happens to each.
//!
//! A chat is deleted only when all of these hold:
//!
//! 1. Two complete reads list it, at least [`super::REPEAT_AFTER`] apart
//!    on this process's monotonic clock. The first sighting lives in memory
//!    only, so a restart starts over. A deletion can't be undone, and the
//!    second read is cheap.
//! 2. Both reads say Entorhinal has caught up with the fleet's log. Right
//!    after a restart it has not; a read that says so counts for nothing.
//! 3. Both reads say no other agent holds the same chat id (under another
//!    harness): such a chat is left stored whole.
//! 4. Every record of who started the chat that the module wrote at its
//!    Setup names the agent the entry says it was started under or the
//!    retired agent. No record is no disagreement.
//! 5. Both stores are ones this build fully knows ([`super::decide`]),
//!    checked again in the transaction that marks the chat `deleting`.
//!
//! A read that fails any of these for a chat forgets its first sighting, and
//! the chat is recorded as left stored with the first reason found. A chat
//! the list no longer names is forgotten. An unknown read forgets every
//! sighting. The module never deletes a chat the list does not name, and
//! Entorhinal's incarnation is never compared.
//! The round holds every due chat before reading its holders, decides them
//! in bounded transactions, and then deletes only the chats marked closed.
//!
//! A chat moved to this computer and never opened here is listed by the ref
//! of its move. It is found through the move journal's activated imports of
//! that ref; when there is none, nothing of it is stored here, which is
//! recorded apart (`retire_refs`). A chat installed by the offline
//! `ck-mc move-in` has no recorded ref, and a deleted journal file loses the
//! tie: such a chat is matched only once Entorhinal lists it as opened here.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::OptionalExtension;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use super::listing::{Listing, RetiredChat, RetiredChats};
use super::{on_writer, rows, Host, Retire};
use crate::agent_data::journal::Imports;

/// Why a chat Entorhinal lists was left stored. `ck doctor` counts each.
pub(crate) const NOT_CAUGHT_UP: &str = "not_caught_up";
pub(crate) const HELD_BY_ANOTHER: &str = "held_by_another";
pub(crate) const RECORD_DISAGREES: &str = "record_disagrees";
pub(crate) const LIST_UNKNOWN: &str = "list_unknown";

/// What was found here for a listed chat that was never opened here.
pub(crate) const NOTHING_STORED_HERE: &str = "nothing_stored_here";
pub(crate) const JOURNAL_UNREADABLE: &str = "journal_unreadable";

/// The first condition a chat's entries in one read fail, if any: point 2
/// (`caught_up`), point 3 (another agent holds the chat id) and point 4
/// (a record of who started it names another agent). `records` are the
/// chat id's records, `(runner, harness, agent)`.
pub(crate) fn judge(
    caught_up: bool,
    entries: &[RetiredChat],
    records: &[(String, String, String)],
) -> Option<&'static str> {
    if !caught_up {
        return Some(NOT_CAUGHT_UP);
    }
    if entries.iter().any(|entry| !entry.also_held_by.is_empty()) {
        return Some(HELD_BY_ANOTHER);
    }
    let named = named(entries);
    if records
        .iter()
        .any(|(_, _, started)| !named.contains(started))
    {
        return Some(RECORD_DISAGREES);
    }
    None
}

/// The agents a chat's entries name: the agents it was started under and
/// the retired agents they lead to.
pub(crate) fn named(entries: &[RetiredChat]) -> BTreeSet<String> {
    entries
        .iter()
        .flat_map(|entry| [entry.agent_id.clone(), entry.retired_agent_id.clone()])
        .collect()
}

/// The chats of one complete read, by the chat id the module keys them by,
/// and what was found for the refs of chats never opened here. `imports`
/// is asked once, and only when an entry was never opened here. `waiting`
/// is set when the move journal was being written: those entries wait for
/// the next round.
pub(crate) struct Grouped {
    pub chats: BTreeMap<String, Vec<RetiredChat>>,
    pub refs: rows::FoundRefs,
    pub waiting: bool,
}

pub(crate) fn group(chats: Vec<RetiredChat>, imports: impl FnOnce() -> Imports) -> Grouped {
    let mut grouped = Grouped {
        chats: BTreeMap::new(),
        refs: BTreeMap::new(),
        waiting: false,
    };
    let mut imports = Some(imports);
    let mut read: Option<Imports> = None;
    for chat in chats {
        if chat.opened_here {
            if let Some(session) = chat.session.clone().filter(|s| !s.trim().is_empty()) {
                grouped.chats.entry(session).or_default().push(chat);
            }
            continue;
        }
        let found = read.get_or_insert_with(|| (imports.take().expect("asked once"))());
        let key = (chat.ref_kind.clone(), chat.reference.clone());
        match found {
            Imports::Busy => grouped.waiting = true,
            Imports::Unreadable(_) => {
                grouped.refs.insert(key, JOURNAL_UNREADABLE);
            }
            Imports::Read(imported) => {
                let sessions: BTreeSet<String> = imported
                    .iter()
                    .filter(|one| one.ref_kind == chat.ref_kind && one.reference == chat.reference)
                    .map(|one| one.session.clone())
                    .filter(|session| !session.trim().is_empty())
                    .collect();
                if sessions.is_empty() {
                    grouped.refs.insert(key, NOTHING_STORED_HERE);
                }
                for session in sessions {
                    grouped.chats.entry(session).or_default().push(chat.clone());
                }
            }
        }
    }
    grouped
}

/// What the store says about the chats of one read: each listed chat id's
/// decided state and records, and the chats left stored before.
struct Stored {
    decided: BTreeMap<String, String>,
    records: BTreeMap<String, Vec<(String, String, String)>>,
    left_stored: Vec<(String, String)>,
}

impl<L: RetiredChats, H: Host> Retire<L, H> {
    /// Act on one read of the list, which started at `started` and ended
    /// at `ended`. `known` says both stores are ones this build fully knows.
    pub(crate) async fn decide(
        self: &Arc<Self>,
        listing: Listing,
        known: bool,
        started: tokio::time::Instant,
        ended: tokio::time::Instant,
    ) {
        let (chats, caught_up) = match listing {
            Listing::Complete { chats, caught_up } => (chats, caught_up),
            Listing::Unknown(why) => {
                self.unknown(&why).await;
                self.retry_list();
                return;
            }
        };
        if caught_up {
            *self.list_retries.lock().expect("retire list retries") = 0;
        } else {
            self.retry_list();
        }
        let grouped = group(chats, || self.host.imports());
        // A failed store read cannot make this list count as a sighting.
        // Forget chats the list no longer names, or all chats if it is behind.
        self.sightings
            .lock()
            .expect("retire sightings")
            .retain(|session, _| caught_up && grouped.chats.contains_key(session));
        // If the journal could not resolve a move's reference to a chat id,
        // the list may still name that chat. Keep its log suppression until we know.
        if !grouped.waiting
            && !grouped
                .refs
                .values()
                .any(|&reason| reason == JOURNAL_UNREADABLE)
        {
            self.move_wait_logged
                .lock()
                .expect("retire move waits")
                .retain(|session| grouped.chats.contains_key(session));
        }
        let sessions: Vec<String> = grouped.chats.keys().cloned().collect();
        let refs = grouped.refs.clone();
        let now = super::now_ms();
        let stored = on_writer(&self.host, move |conn| {
            rows::forget_unknown_member(conn).map_err(|e| e.to_string())?;
            rows::replace_refs(conn, &refs, now).map_err(|e| e.to_string())?;
            let mut stored = Stored {
                decided: BTreeMap::new(),
                records: BTreeMap::new(),
                left_stored: rows::left_stored(conn).map_err(|e| e.to_string())?,
            };
            for session in sessions {
                if let Some((state, _)) =
                    rows::decided(conn, &session).map_err(|e| e.to_string())?
                {
                    stored.decided.insert(session.clone(), state);
                }
                let records = rows::stamps(conn, &session).map_err(|e| e.to_string())?;
                stored.records.insert(session, records);
            }
            Ok(stored)
        })
        .await;
        let stored = match stored {
            Ok(stored) => stored,
            Err(error) => {
                tracing::warn!(%error, "ck-mc: retire: reading what the store holds for retired agents' chats failed; nothing is decided this round");
                if grouped.waiting || (caught_up && !grouped.chats.is_empty()) {
                    self.schedule(started, true);
                }
                return;
            }
        };
        let mut waiting = grouped.waiting;
        let mut due = Vec::new();
        for (session, entries) in &grouped.chats {
            let state = stored.decided.get(session).map(String::as_str);
            if matches!(state, Some("deleting" | "deleted" | "parked")) {
                // Decided before; a delete cut off is finished by `resume`.
                self.forget_sighting(session);
                continue;
            }
            let agent = entries[0].retired_agent_id.clone();
            let records = stored.records.get(session).map_or(&[][..], Vec::as_slice);
            let mut reason = judge(caught_up, entries, records);
            if reason.is_none() && !known {
                reason = Some(super::decide::STORE_NOT_KNOWN);
            }
            if let Some(reason) = reason {
                self.forget_sighting(session);
                self.record_left_stored(session, &agent, reason).await;
                continue;
            }
            let first = self
                .sightings
                .lock()
                .expect("retire sightings")
                .get(session)
                .cloned();
            match first {
                // The second read must have started a minute after the
                // first ended, however long either took.
                Some(first) if started.duration_since(first.ended) >= self.repeat_after => {
                    due.push(super::deciding::Due {
                        session: session.clone(),
                        agent: agent.clone(),
                        first: first.entries,
                        second: entries.clone(),
                    });
                }
                Some(_) => {}
                None => {
                    self.sightings.lock().expect("retire sightings").insert(
                        session.clone(),
                        super::Sighting {
                            ended,
                            agent: agent.clone(),
                            entries: entries.clone(),
                        },
                    );
                    // A record of a condition this read found to hold is
                    // forgotten. Those the decision itself finds (a holder
                    // not covered, a move unfinished) stay until a decision
                    // finds otherwise, so ck doctor keeps seeing them.
                    let owned = session.clone();
                    let _ = on_writer(&self.host, move |conn| {
                        let kept = [
                            super::deciding::HOLDER_NOT_LISTED,
                            super::deciding::MOVE_UNFINISHED,
                        ];
                        let reason: Option<String> = conn
                            .query_row(
                                "SELECT reason FROM retire_chats WHERE session = ?1 AND state = 'left_stored'",
                                [&owned],
                                |row| row.get(0),
                            )
                            .optional()
                            .map_err(|e| e.to_string())?
                            .flatten();
                        if reason.is_some_and(|reason| kept.contains(&reason.as_str())) {
                            return Ok(0);
                        }
                        rows::forget_left_stored(conn, &owned).map_err(|e| e.to_string())
                    })
                    .await;
                    tracing::info!(agent = %agent, session = %session, "ck-mc: retire: Entorhinal lists a retired agent's chat; it is read again in a minute before anything is deleted");
                }
            }
        }
        if !due.is_empty() {
            waiting |= self.delete_round(due).await;
        }
        // Remove the stored reasons for chats the list no longer names.
        let gone: Vec<String> = stored
            .left_stored
            .into_iter()
            .map(|(session, _)| session)
            .filter(|session| !grouped.chats.contains_key(session))
            .collect();
        if !gone.is_empty() {
            let _ = on_writer(&self.host, move |conn| {
                for session in gone {
                    rows::forget_left_stored(conn, &session).map_err(|e| e.to_string())?;
                }
                Ok(())
            })
            .await;
        }
        self.schedule(started, waiting);
    }

    /// An unknown read: every sighting is forgotten, and each chat that had
    /// one, or was left stored, is recorded left stored because the list is
    /// unknown. When a member this build does not know made it unknown, its
    /// path is recorded for `ck doctor` and logged in its own words: such a
    /// list stays unknown until the module is updated, so it must not read
    /// like a passing failure.
    async fn unknown(&self, why: &str) {
        let member = super::listing::unknown_member_path(why).map(str::to_owned);
        match &member {
            Some(path) => {
                if !self.member_warned.swap(true, Ordering::SeqCst) {
                    tracing::warn!(member = %path, "ck-mc: retire: Entorhinal's list has a member this build does not know; retire is paused until the module is updated");
                }
            }
            None => {
                if !self.list_warned.swap(true, Ordering::SeqCst) {
                    tracing::warn!(reason = %why, "ck-mc: retire: Entorhinal's list of retired agents' chats could not be read in full; nothing is deleted until it can");
                }
            }
        }
        let sighted: Vec<(String, String)> = self
            .sightings
            .lock()
            .expect("retire sightings")
            .drain()
            .map(|(session, sighting)| (session, sighting.agent))
            .collect();
        let now = super::now_ms();
        let _ = on_writer(&self.host, move |conn| {
            if let Some(path) = &member {
                rows::note_unknown_member(conn, path, now).map_err(|e| e.to_string())?;
            }
            let mut chats: BTreeMap<String, String> = sighted.into_iter().collect();
            for (session, _) in rows::left_stored(conn).map_err(|e| e.to_string())? {
                let agent: String = conn
                    .query_row(
                        "SELECT agent_id FROM retire_chats WHERE session = ?1",
                        [&session],
                        |row| row.get(0),
                    )
                    .map_err(|e| e.to_string())?;
                chats.entry(session).or_insert(agent);
            }
            for (session, agent) in chats {
                rows::leave_stored(conn, &session, &agent, LIST_UNKNOWN, now)
                    .map_err(|e| e.to_string())?;
            }
            Ok(())
        })
        .await;
    }

    pub(super) fn forget_sighting(&self, session: &str) {
        self.sightings
            .lock()
            .expect("retire sightings")
            .remove(session);
        self.forget_move_wait(session);
    }

    pub(super) fn forget_move_wait(&self, session: &str) {
        self.move_wait_logged
            .lock()
            .expect("retire move waits")
            .remove(session);
    }

    /// Record chat id `session` left stored for `reason`, and log when that
    /// changes its record.
    pub(super) async fn record_left_stored(
        &self,
        session: &str,
        agent: &str,
        reason: &'static str,
    ) {
        let (owned, named) = (session.to_owned(), agent.to_owned());
        let now = super::now_ms();
        let changed = on_writer(&self.host, move |conn| {
            rows::leave_stored(conn, &owned, &named, reason, now).map_err(|e| e.to_string())
        })
        .await;
        if changed == Ok(true) {
            tracing::info!(agent = %agent, session = %session, reason = %reason, "ck-mc: retire: a retired agent's chat was left stored, whole: a condition of its delete does not hold");
        }
    }

    /// Keep a younger sighting's deadline. A chat that was already due when
    /// the read started waits another minute if it is still undecided.
    fn schedule(self: &Arc<Self>, started: tokio::time::Instant, waiting: bool) {
        let now = tokio::time::Instant::now();
        let retry = now + self.repeat_after;
        let earliest = self
            .sightings
            .lock()
            .expect("retire sightings")
            .values()
            .map(|sighting| {
                let due = sighting.ended + self.repeat_after;
                if due <= started {
                    retry
                } else {
                    // The minute can expire during the read; that chat has
                    // not had its due check yet, so wake as soon as possible.
                    due.max(now)
                }
            })
            .min();
        if let Some(due) = earliest.or(waiting.then_some(retry)) {
            self.wake_at(due);
        }
    }

    /// A read was unknown or not caught up: read again after the next step
    /// of [`super::LIST_RETRY`], so a retire does not wait for the next start
    /// or an unrelated change once Entorhinal can answer.
    fn retry_list(self: &Arc<Self>) {
        let wait = {
            let mut retries = self.list_retries.lock().expect("retire list retries");
            let wait = super::LIST_RETRY[(*retries).min(super::LIST_RETRY.len() - 1)];
            *retries += 1;
            wait
        };
        self.wake_at(tokio::time::Instant::now() + wait);
    }

    /// Make sure a round runs at `due` at the latest. One timer is kept: an
    /// earlier one still pending stands, since the round it starts sets the
    /// next.
    pub(super) fn wake_at(self: &Arc<Self>, due: tokio::time::Instant) {
        {
            let mut timer = self.timer.lock().expect("retire timer");
            if timer.is_some_and(|set| set <= due && set > tokio::time::Instant::now()) {
                return;
            }
            *timer = Some(due);
        }
        let this = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep_until(due).await;
            {
                let mut timer = this.timer.lock().expect("retire timer");
                if *timer == Some(due) {
                    *timer = None;
                }
            }
            this.bump();
        });
    }
}
