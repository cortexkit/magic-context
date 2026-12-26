//! Deleting a retired agent's chat data.
//!
//! When an agent is retired, Magic Context removes what it stores of that
//! agent's chats on this computer, whole: every row the list in [`tables`]
//! covers in `mc.db`, and the chat's state in `sessions.db`. Project
//! memories, promoted primers and smart notes belong to the project and
//! stay. A deleted chat id is closed on this computer for ever: Setup,
//! moves in and moves out are refused.
//!
//! Which chats belong to a retired agent is not this module's to work
//! out. Entorhinal records which agent each chat was started under and
//! follows merges itself; the module acts only on the chats Entorhinal
//! lists. The record a chat's Setup writes ([`record_setup`]) is a
//! write-once fact that is never changed: it can only keep a chat stored
//! when it names another agent.

pub(crate) mod decide;
pub(crate) mod deciding;
pub(crate) mod delete;
pub(crate) mod fence;
pub(crate) mod holders;
pub(crate) mod listing;
pub(crate) mod metadata;
pub(crate) mod move_records;
pub(crate) mod rescore;
pub(crate) mod round;
pub(crate) mod rows;
pub(crate) mod scrub;
pub(crate) mod tables;
pub(crate) mod wal;
pub(crate) mod wire;

#[cfg(test)]
pub(crate) mod tests;

// Run by hand on copies of a real store pair before a build is placed.
#[cfg(test)]
#[path = "rehearsal_tests.rs"]
mod rehearsal_tests;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::Connection;
use tokio::sync::{oneshot, Notify};

use crate::agent_data::gate::Retired;
use crate::search::background::ContextWriter;
use rows::{Role, Row};

/// The marker in Entorhinal's `entorhinal.changes` bucket that changes with
/// every agent-identity change, a retire or merge among them.
pub(crate) const AGENTS_MARKER: &str = "agents";

/// What a retire reaches outside `mc.db` and Entorhinal.
pub(crate) trait Host: Send + Sync + 'static {
    /// Queue `job` on the background writer's connection to `mc.db`.
    /// `false` when the writer has stopped.
    fn write(&self, job: crate::search::background::ContextJob) -> bool;
    /// Whether an unfinished move holds chat id `session` under any runner
    /// or harness (frozen, staged or being installed), or the move journal
    /// can't be read.
    fn frozen(&self, session: &str) -> bool;
    /// Hold chat id `session` under every runner and harness, unless a
    /// move's prepare is working on it; returns whether it is held. From now
    /// on no Setup, notice or move starts for it.
    fn hold_deciding(&self, session: &str) -> bool;
    /// Hold chat id `session` as `state` (being deleted or deleted).
    fn hold(&self, session: &str, state: Retired);
    /// Serve chat id `session` again: it was left stored.
    fn release(&self, session: &str);
    /// Stop every loaded chat with this id and wait until its worker and
    /// every summary or filing run it started have ended, so none of them
    /// writes after this returns.
    fn stop(&self, session: &str) -> Stopped;
    /// Delete the state of `(runner, harness, session)` in `sessions.db`;
    /// how many rows went.
    fn clear_sessions_db(&self, runner: &str, harness: &str, session: &str) -> Result<u64, String>;
    /// Delete the files kept beside the stores of chat id `session`, under
    /// `harness` or, without one, under every harness: the snapshots of an
    /// aborted move and the copies of damaged summaries.
    fn remove_kept_files(&self, _harness: Option<&str>, _session: &str) -> Result<(), String> {
        Ok(())
    }
    /// The chats with this id in `sessions.db`: `(runner, harness)`.
    fn holders(&self, session: &str) -> Result<Vec<(String, String)>, String>;
    /// The tables of `sessions.db` this build does not know.
    fn unknown_session_tables(&self) -> Result<Vec<String>, String>;
    /// Try once, without waiting, to empty `sessions.db`'s write-ahead log
    /// ([`wal::try_reset`]).
    fn reset_sessions_log(&self) -> Result<wal::Reset, String>;
    /// Ask Engram to discard this module's stream in a session
    /// (`session.discard {sessionRef}`): the reply's result, or the refusal.
    fn discard(&self, session_ref: String) -> Discarding;
    /// The sessions the move journal's activated imports installed here,
    /// with the refs of their moves.
    fn imports(&self) -> crate::agent_data::journal::Imports;
    /// The sessions among `names` that have a stream on Engram's door
    /// ([`crate::agent_data::Journal::streamed`]).
    fn streamed(&self, names: &[(String, String)]) -> Vec<SessionRef>;
}

/// The answer [`Host::discard`] waits for.
pub(crate) type Discarding = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = Result<serde_json::Value, crate::client::DoorRefusal>>
            + Send,
    >,
>;

/// How long one `session.discard` may take.
const DISCARD_BUDGET: Duration = Duration::from_secs(10);

/// Engram refusals that mean "try again later" (its session writer
/// contract): an agent move that has not finished still reserves the
/// session, the stream's history is still being verified, or Engram's
/// session door is temporarily busy or unavailable.
const DISCARD_RETRY: &[&str] = &[
    "trim_cut_reserved",
    "lease_acquiring",
    "lease_unavailable",
    "unavailable",
    "busy",
];

/// The Engram session ref of a chat held under `runner` and `harness`.
pub(crate) fn engram_ref(runner: &str, harness: &str, session: &str) -> String {
    cortexkit_role_llm_runner::session_ref(&cortexkit_role_llm_runner::SessionIdentity {
        runner,
        harness,
        session,
    })
}

/// The wait [`Host::stop`] returns.
pub(crate) type Stopped = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// Run `job` on the background writer and wait for its result.
pub(crate) async fn on_writer<H: Host, T: Send + 'static>(
    host: &H,
    job: impl FnOnce(&mut Connection) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let (sent, answer) = oneshot::channel();
    let queued = host.write(Box::new(move |conn| {
        let _ = sent.send(match conn {
            Some(conn) => job(conn),
            None => Err("mc.db could not be opened".into()),
        });
    }));
    if !queued {
        return Err("the background writer has stopped".into());
    }
    answer
        .await
        .map_err(|_| "the background writer dropped the job".to_owned())?
}

/// Delete the state in `sessions.db` and the kept files of the names
/// ([`move_records::earlier_names`]) an erased chat had before it moved to
/// another harness; how many rows went. A name's other harnesses are other
/// chats.
pub(crate) fn clear_earlier_names<H: Host>(
    host: &H,
    names: &[(String, String)],
) -> Result<u64, String> {
    let mut rows = 0;
    for (harness, session) in names {
        host.remove_kept_files(Some(harness), session)?;
        for (runner, held) in host.holders(session)? {
            if held == *harness {
                rows += host.clear_sessions_db(&runner, &held, session)?;
            }
        }
    }
    Ok(rows)
}

/// The streams on Engram's door of chat `session` under `names`, its present
/// name and the ones it had before a harness switch.
pub(crate) fn erased_streams<H: Host>(
    host: &H,
    session: &str,
    names: &[(String, String)],
) -> Vec<rows::ErasedStream> {
    host.streamed(names)
        .into_iter()
        .map(|stream| rows::ErasedStream {
            chat: session.to_owned(),
            runner: stream.runner,
            harness: stream.harness,
            session: stream.session,
        })
        .collect()
}

/// Wall-clock milliseconds, as the retire's tables keep times.
pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

/// Whether `agent` is a usable agent id: not empty and not only blanks. An
/// unusable id is never recorded or deleted for.
pub(crate) fn usable_agent(agent: &str) -> bool {
    !agent.trim().is_empty()
}

/// The retire's work, one round at a time: woken at start and by each
/// change of the agent-identity marker, with changes during a round folded
/// into one more.
///
/// A chat is deleted only when two complete reads of Entorhinal's list,
/// at least [`REPEAT_AFTER`] apart on this process's monotonic clock, both
/// meet every condition of [`round`]. The first sighting of each chat is
/// kept in memory only, so a restart starts every proof over.
pub(crate) struct Retire<L, H> {
    pub(crate) source: L,
    pub(crate) host: H,
    wake: Notify,
    /// A round is due.
    full: AtomicBool,
    /// An Engram discard got an answer this build does not know since start.
    discard_warned: AtomicBool,
    /// Engram streams already reported as waiting for operator repair since start.
    discard_recovery_warned: Mutex<HashSet<String>>,
    /// The first read that met every condition for a chat id.
    sightings: Mutex<HashMap<String, Sighting>>,
    /// Chats already reported as waiting for the move that holds them.
    move_wait_logged: Mutex<HashSet<String>>,
    /// When the next round a sighting waits for is due, if one is set.
    timer: Mutex<Option<tokio::time::Instant>>,
    /// The list was found unknown since start (logged once).
    list_warned: AtomicBool,
    /// The list was found to have a member this build does not know since
    /// start (logged once, apart from the other reasons).
    member_warned: AtomicBool,
    /// A store was found to hold tables this build does not fully know
    /// since start (logged once).
    store_warned: AtomicBool,
    /// The first round since start has begun reading the list.
    first_read: AtomicBool,
    /// `mc.db`'s schema version when its tables were last found fully
    /// known: the check reads every table's columns, so it is made again
    /// only when the schema changed.
    known_schema: Mutex<Option<i64>>,
    /// The marker watch has reported the marker at least once.
    marker_seen: AtomicBool,
    /// Wakes the start round when the marker watch first reports.
    marker_first: Notify,
    /// How many reads in a row were unknown or not caught up: the next read
    /// waits longer each time, up to [`LIST_RETRY`]'s last step.
    list_retries: Mutex<usize>,
    /// When the delete of a chat whose last attempt failed may be tried
    /// again in this process ([`ATTEMPT_RETRY`]).
    next_attempt: Mutex<HashMap<String, tokio::time::Instant>>,
    repeat_after: Duration,
}

/// The first read that met every condition for a chat id.
#[derive(Clone, Debug)]
pub(crate) struct Sighting {
    /// When that read ended: the second read must start at least
    /// [`REPEAT_AFTER`] later, so the two are a minute apart however long
    /// either took.
    pub ended: tokio::time::Instant,
    /// The retired agent it named.
    pub agent: String,
    /// Its entries for the chat id: every holder found here must be covered
    /// by these and by the second read's ([`holders`]).
    pub entries: Vec<listing::RetiredChat>,
}

/// How long after a read that was unknown or not caught up the list is read
/// again, step by step: Entorhinal right after a restart is not caught up
/// for a while, and nothing else may wake the module when it is.
pub(crate) const LIST_RETRY: &[Duration] = &[
    Duration::from_secs(60),
    Duration::from_secs(120),
    Duration::from_secs(300),
    Duration::from_secs(600),
];

/// How long after a failed attempt to finish a delete the next is made in
/// the same process: a minute after the first, ten after the second. The
/// third failure parks it ([`rows::PARK_AFTER`]).
pub(crate) const ATTEMPT_RETRY: [Duration; 2] = [Duration::from_secs(60), Duration::from_secs(600)];

/// How long the start round waits for the marker watch's first report.
pub(crate) const MARKER_WAIT: Duration = Duration::from_secs(10);

/// How long the second read that lets a chat be deleted comes after the
/// first, at least.
pub(crate) const REPEAT_AFTER: Duration = Duration::from_secs(60);

/// How dealing with one chat ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Done {
    /// Deleted, or decided before.
    Deleted,
    /// Left stored, for this reason.
    LeftStored(&'static str),
    /// A move holds it, or a move's prepare is working on it: later.
    Later,
}

impl<L: listing::RetiredChats, H: Host> Retire<L, H> {
    pub(crate) fn new(source: L, host: H) -> Arc<Self> {
        Self::with_repeat(source, host, REPEAT_AFTER)
    }

    pub(crate) fn with_repeat(source: L, host: H, repeat_after: Duration) -> Arc<Self> {
        Arc::new(Self {
            source,
            host,
            wake: Notify::new(),
            full: AtomicBool::new(false),
            discard_warned: AtomicBool::new(false),
            discard_recovery_warned: Mutex::default(),
            sightings: Mutex::default(),
            move_wait_logged: Mutex::default(),
            timer: Mutex::default(),
            list_warned: AtomicBool::new(false),
            member_warned: AtomicBool::new(false),
            store_warned: AtomicBool::new(false),
            first_read: AtomicBool::new(false),
            known_schema: Mutex::default(),
            marker_seen: AtomicBool::new(false),
            marker_first: Notify::new(),
            list_retries: Mutex::default(),
            next_attempt: Mutex::default(),
            repeat_after,
        })
    }

    /// Ask Engram to discard this module's stream in every session of a
    /// deleted chat that still waits for it, retired or erased. A discard
    /// never blocks or undoes the local delete: one refused or unanswered
    /// stays pending and is asked again at the next start or marker change. A
    /// session where this module wrote no stream answers success with floor
    /// 0, so a retire keeps no record of which sessions have a stream.
    /// Returns whether one is worth asking for again soon.
    pub(crate) async fn discard_pending(&self) -> bool {
        let pending = on_writer(&self.host, |conn| {
            let read = || Ok((rows::pending_discards(conn)?, rows::erased_streams(conn)?));
            read().map_err(|e: rusqlite::Error| e.to_string())
        })
        .await;
        let (retired, erased) = match pending {
            Ok(pending) => pending,
            Err(error) => {
                tracing::warn!(%error, "ck-mc: retire: reading the Engram discards still to do failed; they are tried at the next check");
                return true;
            }
        };
        let mut waiting = false;
        for (session, refs) in retired {
            for session_ref in refs {
                if !self.discard(&session, &session_ref).await {
                    waiting = true;
                    continue;
                }
                let session = session.clone();
                let _ = on_writer(&self.host, move |conn| {
                    rows::discarded(conn, &session, &session_ref).map_err(|e| e.to_string())
                })
                .await;
            }
        }
        for (session_ref, stream) in erased {
            if !self.nothing_uses(&stream) {
                continue;
            }
            if !self.discard(&stream.session, &session_ref).await {
                waiting = true;
                continue;
            }
            let _ = on_writer(&self.host, move |conn| {
                rows::erased_stream_discarded(conn, &session_ref).map_err(|e| e.to_string())
            })
            .await;
        }
        waiting
    }

    /// An erased chat's id can be served again, unlike a retired one's: by a
    /// move back to this computer, for one. Its stream is then in use again,
    /// here or, after another move, elsewhere.
    fn nothing_uses(&self, stream: &rows::ErasedStream) -> bool {
        let name = [(stream.harness.clone(), stream.session.clone())];
        let released = !self
            .host
            .streamed(&name)
            .iter()
            .any(|one| one.runner == stream.runner);
        let held = self.host.holders(&stream.session).map_or(true, |holders| {
            holders.contains(&(stream.runner.clone(), stream.harness.clone()))
        });
        !released && !held && !self.host.frozen(&stream.session)
    }

    /// Ask for one discard. Returns whether Engram did it.
    async fn discard(&self, session: &str, session_ref: &str) -> bool {
        let answer =
            tokio::time::timeout(DISCARD_BUDGET, self.host.discard(session_ref.to_owned()))
                .await
                .unwrap_or_else(|_| {
                    Err(crate::client::DoorRefusal::unavailable("no answer in time"))
                });
        match discard_outcome(&answer) {
            Discard::Done => return true,
            Discard::Later => {}
            Discard::RestoreRecoveryPending => {
                if self
                    .discard_recovery_warned
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(session_ref.to_owned())
                {
                    tracing::warn!(session = %session_ref, "ck-mc: retire: Engram did not discard a deleted chat's stream; the discard stays pending until the operator repairs Engram's restore recovery");
                }
            }
            Discard::Unrecognised(why) => {
                if !self.discard_warned.swap(true, Ordering::SeqCst) {
                    tracing::warn!(session = %session, reason = %why, "ck-mc: retire: Engram did not discard a deleted chat's stream and gave an answer this build does not know; it stays pending and is asked again at the next start or change");
                }
            }
        }
        false
    }

    /// Entorhinal's agent-identity marker changed: check again. A change
    /// while a round runs causes exactly one more.
    pub(crate) fn bump(&self) {
        self.full.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }

    /// The marker watch reported the agent-identity marker. Its first report
    /// is the marker as it stands, not a change: the start round waits for
    /// it ([`Self::run`]) and then reads the list, so that report causes no
    /// second round. A first report that comes after the start round began
    /// reading (the watch took longer than [`MARKER_WAIT`]) may describe a
    /// change the read missed, and causes one more.
    pub(crate) fn marker_changed(&self) {
        let first = !self.marker_seen.swap(true, Ordering::SeqCst);
        if first {
            self.marker_first.notify_one();
            if !self.first_read.load(Ordering::SeqCst) {
                return;
            }
        }
        self.bump();
    }

    /// A round at start, once the marker watch has reported the marker (or
    /// after [`MARKER_WAIT`]), then a round after each change of the marker,
    /// for as long as the module runs.
    pub(crate) async fn run(self: Arc<Self>) {
        let _ = tokio::time::timeout(MARKER_WAIT, self.marker_first.notified()).await;
        self.bump();
        loop {
            self.wake.notified().await;
            self.step().await;
        }
    }

    /// The work one wake-up asks for.
    pub(crate) async fn step(self: &Arc<Self>) {
        if self.full.swap(false, Ordering::SeqCst) {
            self.check().await;
        }
    }

    /// One round: name a store this build does not fully know before
    /// anything is written, finish the deletes a restart or an error cut
    /// off, ask Engram for the discards still due, then read Entorhinal's
    /// list and act on it ([`round`]).
    pub(crate) async fn check(self: &Arc<Self>) {
        let search_owners = Arc::new(delete::SearchOwnerWarnings::default());
        let known = self.store_known().await;
        if known {
            self.resume_spaced(true, &search_owners).await;
            self.discard_pending().await;
        }
        self.first_read.store(true, Ordering::SeqCst);
        let started = tokio::time::Instant::now();
        let listing = self.source.read().await;
        let ended = tokio::time::Instant::now();
        self.decide(listing, known, started, ended, &search_owners)
            .await;
        search_owners.log();
    }

    /// Whether both stores are ones this build fully knows. When one is not,
    /// its tables are named in the log once per start, before the round
    /// writes anything: a store of an unexpected shape (an earlier build's,
    /// for one) may lack a table the round writes to.
    async fn store_known(&self) -> bool {
        let sessions = self.host.unknown_session_tables();
        let known_at = *self.known_schema.lock().expect("retire known schema");
        let context = on_writer(&self.host, move |conn| {
            let version: i64 = conn
                .pragma_query_value(None, "schema_version", |row| row.get(0))
                .map_err(|e| e.to_string())?;
            if known_at == Some(version) {
                return Ok((version, Vec::new()));
            }
            Ok((
                version,
                decide::unknown_tables(conn).map_err(|e| e.to_string())?,
            ))
        })
        .await
        .map(|(version, unknown)| {
            if unknown.is_empty() {
                *self.known_schema.lock().expect("retire known schema") = Some(version);
            }
            unknown
        });
        let unknown: Vec<String> = match (context, sessions) {
            (Ok(context), Ok(sessions)) => context
                .into_iter()
                .map(|table| format!("context.{table}"))
                .chain(
                    sessions
                        .into_iter()
                        .map(|table| format!("sessions.{table}")),
                )
                .collect(),
            (Err(error), _) | (_, Err(error)) => vec![format!("(could not be read: {error})")],
        };
        if unknown.is_empty() {
            return true;
        }
        if !self.store_warned.swap(true, Ordering::SeqCst) {
            tracing::warn!(unknown_tables = %unknown.join(","), "ck-mc: retire: a store holds tables this build does not fully know; no chat is deleted until the module is updated");
        }
        false
    }

    /// Finish every delete a restart or an error cut off. A chat in
    /// `deleting` was decided and is partly deleted and fenced: it is
    /// finished without asking again.
    #[cfg(test)]
    pub(crate) async fn resume(self: &Arc<Self>) {
        let search_owners = Arc::new(delete::SearchOwnerWarnings::default());
        self.resume_spaced(false, &search_owners).await;
        search_owners.log();
    }

    /// [`Self::resume`]; with `spaced`, a chat whose last attempt in this
    /// process failed waits for its retry time ([`ATTEMPT_RETRY`]).
    async fn resume_spaced(
        self: &Arc<Self>,
        spaced: bool,
        search_owners: &Arc<delete::SearchOwnerWarnings>,
    ) {
        let deleting = match on_writer(&self.host, |conn| {
            rows::deleting(conn).map_err(|e| e.to_string())
        })
        .await
        {
            Ok(deleting) => deleting,
            Err(error) => {
                tracing::warn!(%error, "ck-mc: retire: reading the chats being deleted failed; they are finished at the next check");
                return;
            }
        };
        let now = tokio::time::Instant::now();
        let mut move_records = None;
        let mut finished = false;
        for (session, agent) in deleting {
            let due = self
                .next_attempt
                .lock()
                .expect("retire attempts")
                .get(&session)
                .copied();
            if let Some(due) = due.filter(|due| spaced && *due > now) {
                self.wake_at(due);
                continue;
            }
            if move_records.is_none() {
                move_records = Some(self.move_record_snapshot().await);
            }
            let records = move_records.as_ref().expect("there is a delete to retry");
            finished |= self
                .finish_counting(&agent, &session, records, search_owners)
                .await
                .is_ok();
        }
        if finished {
            self.reset_logs().await;
        }
    }

    /// Try the parked delete of chat id `session` once more, as a round
    /// finishes a delete that was cut off: a caller asked for this chat to be
    /// erased, and a parked delete may have left part of its data stored.
    /// Another failure parks it again. `false` when the chat is not deleted
    /// afterwards, for whatever reason (already logged).
    pub(crate) async fn retry_parked(self: &Arc<Self>, session: &str) -> bool {
        // A round deletes nothing either while a store has unknown tables.
        if !self.store_known().await {
            return false;
        }
        let chat = session.to_owned();
        let agent = match on_writer(&self.host, move |conn| {
            rows::unpark(conn, &chat, now_ms()).map_err(|e| e.to_string())
        })
        .await
        {
            Ok(Some(agent)) => agent,
            // Another call took the delete up first and is still at it.
            Ok(None) => return false,
            Err(error) => {
                tracing::warn!(session = %session, %error, "ck-mc: retire: a parked delete could not be tried again");
                return false;
            }
        };
        let search_owners = Arc::new(delete::SearchOwnerWarnings::default());
        let finished = self
            .finish_counting(
                &agent,
                session,
                &self.move_record_snapshot().await,
                &search_owners,
            )
            .await
            .is_ok();
        search_owners.log();
        finished
    }

    /// After deletes: try to reset both stores' write-ahead logs, which
    /// still hold older versions of the pages the deletes overwrote. Each
    /// try waits for no lock; a store whose log a reader or writer is using
    /// is tried again [`wal::APART`] later, [`wal::ATTEMPTS`] times in all,
    /// and then left to ordinary work, which resets the log later. The
    /// outcome is logged per store.
    pub(crate) async fn reset_logs(self: &Arc<Self>) {
        let mut pending: Vec<(&str, String)> =
            vec![("context", String::new()), ("sessions", String::new())];
        for attempt in 1..=wal::ATTEMPTS {
            let mut still = Vec::new();
            for (store, _) in pending {
                let tried = if store == "context" {
                    on_writer(&self.host, |conn| wal::try_reset(conn)).await
                } else {
                    self.host.reset_sessions_log()
                };
                match tried {
                    Ok(wal::Reset::Done) => {
                        tracing::info!(store = %store, attempt = attempt, "ck-mc: retire: a store's write-ahead log was emptied after a delete");
                    }
                    Ok(wal::Reset::NoLog) => {}
                    Ok(wal::Reset::Busy) => {
                        still.push((store, "a reader or writer was using the log".to_owned()));
                    }
                    Err(error) => still.push((store, error)),
                }
            }
            pending = still;
            if pending.is_empty() {
                return;
            }
            if attempt < wal::ATTEMPTS {
                tokio::time::sleep(wal::APART).await;
            }
        }
        for (store, reason) in pending {
            tracing::info!(store = %store, attempts = wal::ATTEMPTS, reason = %reason, "ck-mc: retire: a store's write-ahead log could not be emptied after a delete; ordinary work empties it later");
        }
    }

    /// [`Self::finish`], counting a failure. Every failed attempt counts,
    /// whatever its error and whenever it happens, so a delete that keeps
    /// failing always ends: after [`rows::PARK_AFTER`] it is parked, which
    /// stops it holding the fence up and making every nightly run be thrown
    /// away; `ck doctor` reports it, and only an erase of the chat tries it
    /// again ([`Self::retry_parked`]). Until then the next attempt in this
    /// process waits [`ATTEMPT_RETRY`].
    pub(crate) async fn finish_counting(
        self: &Arc<Self>,
        agent: &str,
        session: &str,
        move_records: &Result<Arc<move_records::MoveRecords>, String>,
        search_owners: &Arc<delete::SearchOwnerWarnings>,
    ) -> Result<(), String> {
        self.finish_counting_with_harnesses(agent, session, move_records, None, search_owners)
            .await
    }

    pub(crate) async fn finish_counting_with_harnesses(
        self: &Arc<Self>,
        agent: &str,
        session: &str,
        move_records: &Result<Arc<move_records::MoveRecords>, String>,
        harnesses: Option<BTreeSet<String>>,
        search_owners: &Arc<delete::SearchOwnerWarnings>,
    ) -> Result<(), String> {
        let finished = match move_records {
            Ok(records) => {
                self.finish(
                    agent,
                    session,
                    Arc::clone(records),
                    harnesses,
                    Arc::clone(search_owners),
                )
                .await
            }
            Err(error) => Err(error.clone()),
        };
        let Err(error) = finished else {
            self.next_attempt
                .lock()
                .expect("retire attempts")
                .remove(session);
            return Ok(());
        };
        let (owned, failure) = (session.to_owned(), error.clone());
        let now = now_ms();
        let counted = on_writer(&self.host, move |conn| {
            let attempts =
                rows::failed_attempt(conn, &owned, &failure).map_err(|e| e.to_string())?;
            if attempts >= rows::PARK_AFTER {
                return rows::park(conn, &owned, now)
                    .map(|parked| (attempts, parked))
                    .map_err(|e| e.to_string());
            }
            Ok((attempts, false))
        })
        .await;
        match counted {
            Ok((_, true)) => {
                self.host.hold(session, Retired::Deleted);
                self.next_attempt
                    .lock()
                    .expect("retire attempts")
                    .remove(session);
                tracing::error!(agent = %agent, session = %session, %error, "ck-mc: retire: a chat's delete failed three times; it is parked and no longer tried, and the chat stays closed");
            }
            Ok((attempts, false)) => {
                let wait = ATTEMPT_RETRY[usize::from(attempts > 1)];
                let due = tokio::time::Instant::now() + wait;
                self.next_attempt
                    .lock()
                    .expect("retire attempts")
                    .insert(session.to_owned(), due);
                self.wake_at(due);
                tracing::warn!(agent = %agent, session = %session, %error, "ck-mc: retire: finishing a chat's delete failed; it is tried again later");
            }
            Err(count_error) => {
                tracing::warn!(agent = %agent, session = %session, %error, %count_error, "ck-mc: retire: finishing a chat's delete failed and the failure could not be counted; it is tried again at the next check");
            }
        }
        Err(error)
    }

    pub(crate) async fn move_record_snapshot(
        &self,
    ) -> Result<Arc<move_records::MoveRecords>, String> {
        on_writer(&self.host, |conn| {
            move_records::MoveRecords::read(conn)
                .map(Arc::new)
                .map_err(|error| format!("reading move metadata before deleting chats: {error}"))
        })
        .await
    }

    /// Delete chat id `session` of retired agent `agent` alone, as a round
    /// deletes the chats it decided ([`deciding`]), without the round's look
    /// for other holders: hold it, drain its running work, then decide it in
    /// one store transaction ([`deciding::mark`]) and delete it whole. Tests
    /// of the delete itself use it; a round always goes through
    /// [`Self::delete_round`].
    #[cfg(test)]
    pub(crate) async fn delete_chat(
        self: &Arc<Self>,
        agent: &str,
        session: &str,
        named: &std::collections::BTreeSet<String>,
    ) -> Result<Done, String> {
        let search_owners = Arc::new(delete::SearchOwnerWarnings::default());
        let decided = {
            let session = session.to_owned();
            on_writer(&self.host, move |conn| {
                rows::decided(conn, &session).map_err(|e| e.to_string())
            })
            .await?
        };
        if let Some((state, _)) = decided {
            if state == "deleting" {
                self.finish_counting(
                    agent,
                    session,
                    &self.move_record_snapshot().await,
                    &search_owners,
                )
                .await?;
                self.reset_logs().await;
                return Ok(Done::Deleted);
            }
            if state == "deleted" || state == "parked" {
                return Ok(Done::Deleted);
            }
        }
        if !self.host.hold_deciding(session) {
            return Ok(Done::Later);
        }
        if self.host.frozen(session) {
            self.host.release(session);
            tracing::info!(agent = %agent, session = %session, "ck-mc: retire: a move holds a retired agent's chat; it is dealt with at a later check");
            return Ok(Done::Later);
        }
        self.host.stop(session).await;
        let prepared = (|| {
            Ok::<_, String>((
                self.host.holders(session)?,
                self.host.unknown_session_tables()?,
            ))
        })();
        let (holders, sessions_unknown) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                self.host.release(session);
                return Err(error);
            }
        };
        let chat = deciding::ToMark {
            session: session.to_owned(),
            agent: agent.to_owned(),
            named: named.clone(),
            holders,
        };
        let marked = on_writer(&self.host, move |conn| {
            deciding::mark(conn, vec![chat], &sessions_unknown, None, now_ms())
        })
        .await;
        let done = match marked {
            Ok(mut marked) => marked.pop().map_or(Done::Later, |(_, done)| done),
            Err(error) => {
                self.host.release(session);
                return Err(error);
            }
        };
        match done {
            Done::Deleted => {
                self.host.hold(session, Retired::Deleting);
                self.finish_counting(
                    agent,
                    session,
                    &self.move_record_snapshot().await,
                    &search_owners,
                )
                .await?;
                self.reset_logs().await;
            }
            Done::LeftStored(reason) => {
                self.host.release(session);
                tracing::info!(agent = %agent, session = %session, reason = %reason, "ck-mc: retire: a retired agent's chat was left stored, whole: a condition of its delete does not hold");
            }
            Done::Later => self.host.release(session),
        }
        Ok(done)
    }

    /// Delete chat id `session`, already `deleting`, whole: the files kept of
    /// it beside the stores and what it left under earlier names, then its
    /// `mc.db` rows, then its state in `sessions.db` under every runner and
    /// harness, then mark it `deleted`. Every step can run again.
    async fn finish(
        self: &Arc<Self>,
        agent: &str,
        session: &str,
        move_records: Arc<move_records::MoveRecords>,
        harnesses: Option<BTreeSet<String>>,
        search_owners: Arc<delete::SearchOwnerWarnings>,
    ) -> Result<(), String> {
        let started = Instant::now();
        self.host.hold(session, Retired::Deleting);
        self.host.stop(session).await;
        let harnesses = match harnesses {
            Some(harnesses) => harnesses,
            // On retry the original decision is durable. A staging writer
            // can no longer introduce scratch for this closed id.
            None if move_records.saw_scratch => self.holders(session, &[]).await?.harnesses(),
            None => BTreeSet::new(),
        };
        self.host.remove_kept_files(None, session)?;
        // Before the delete below takes the move records that name them.
        let mut state_rows = 0;
        let moved_as = move_records.harnesses(session);
        if !moved_as.is_empty() {
            let chat = session.to_owned();
            let names = on_writer(&self.host, move |conn| {
                let mut names = Vec::new();
                for harness in moved_as {
                    names.extend(
                        move_records::earlier_names(conn, &harness, &chat)
                            .map_err(|error| error.to_string())?,
                    );
                }
                Ok(names)
            })
            .await?;
            let streams = erased_streams(&self.host, session, &names);
            if !streams.is_empty() {
                on_writer(&self.host, move |conn| {
                    rows::record_erased_streams(conn, &streams).map_err(|error| error.to_string())
                })
                .await?;
            }
            state_rows += clear_earlier_names(&self.host, &names)?;
        }
        let removed = {
            let (session, agent) = (session.to_owned(), agent.to_owned());
            on_writer(&self.host, move |conn| {
                delete::delete_with_harnesses(
                    conn,
                    delete::Target {
                        session: &session,
                        agent: &agent,
                    },
                    &move_records,
                    harnesses,
                    &search_owners,
                )
            })
            .await?
        };
        for (runner, harness) in self.host.holders(session)? {
            state_rows += self.host.clear_sessions_db(&runner, &harness, session)?;
        }
        let (fenced, clause_rows) = {
            let session = session.to_owned();
            let now = now_ms();
            on_writer(&self.host, move |conn| {
                rows::finish_delete(conn, &session, now).map_err(|e| e.to_string())
            })
            .await?
        };
        self.host.hold(session, Retired::Deleted);
        if fenced > 0 {
            tracing::warn!(agent = %agent, session = %session, fenced_writes = fenced, "ck-mc: retire: writes reached a chat while it was being deleted and were dropped");
        }
        tracing::info!(
            agent = %agent,
            session = %session,
            context_rows = removed.rows,
            orphan_move_batches = removed.orphan_move_batches,
            excerpts_cleared = removed.excerpts,
            copies_cleared = removed.scrubbed,
            quotes_removed = removed.quotes,
            clause_evidence_rows = clause_rows,
            sessions_rows = state_rows,
            transactions = removed.transactions,
            longest_transaction_ms = removed.longest.as_millis() as u64,
            longest_step = %removed.longest_phase,
            longest_rows = removed.longest_rows,
            longest_first_batch = removed.longest_first,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "ck-mc: retire: deleted a retired agent's chat data for one chat"
        );
        // Engram's discards for this chat were recorded with the decision
        // to delete it; the next round (at start or when Entorhinal's
        // agent-identity marker changes) asks for them.
        Ok(())
    }
}

/// What one `session.discard` answer means.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Discard {
    /// Discarded (`{floor}`).
    Done,
    /// A refusal Engram's contract says to retry later.
    Later,
    /// Discard stays pending, but Engram needs operator repair before it can succeed.
    RestoreRecoveryPending,
    /// An answer this build does not know (an unknown method among them):
    /// kept pending.
    Unrecognised(String),
}

/// Classify a `session.discard` answer.
pub(crate) fn discard_outcome(
    answer: &Result<serde_json::Value, crate::client::DoorRefusal>,
) -> Discard {
    match answer {
        Ok(result) if result.get("floor").is_some_and(serde_json::Value::is_u64) => Discard::Done,
        Ok(result) => Discard::Unrecognised(format!("a reply without a floor: {result}")),
        Err(refusal) if DISCARD_RETRY.contains(&refusal.code.as_str()) => Discard::Later,
        Err(refusal) if refusal.code == "restore_recovery_pending" => {
            Discard::RestoreRecoveryPending
        }
        Err(refusal) => {
            Discard::Unrecognised(format!("refused {}: {}", refusal.code, refusal.message))
        }
    }
}

/// Record, once per loaded chat, which agent it belongs to: the agent the
/// route's scope names (the stamp), with the chat's role from its preset.
/// The row is written by the background writer, so Setup waits for nothing.
/// A chat id a retire closed is refused at Setup and never gets here; a
/// chat whose memory context says Entorhinal reported its agent gone is not
/// recorded either. A quick chat never belongs to the retired-agent sweep.
pub(crate) fn record_setup(
    writer: Option<&ContextWriter>,
    route: &crate::route::Route,
    session: &mut crate::session::Session,
) {
    let preset = session.preset();
    if preset.clean_slate() || !session.take_agent_record() {
        return;
    }
    let Some(agent) = route
        .agent_id
        .as_deref()
        .filter(|agent| usable_agent(agent))
    else {
        return;
    };
    if session.agent_reported_gone() {
        tracing::warn!(agent = %agent, runner = %route.session.runner, harness = %route.session.harness, session = %route.session.session, "ck-mc: retire: a session is running for an agent Entorhinal reports gone; it is not recorded for that agent");
        return;
    }
    let Some(writer) = writer else { return };
    let role = match preset {
        crate::catalog::Preset::Head => Role::Head,
        // Every non-head chat attributed to an agent has the delegated role.
        crate::catalog::Preset::Worker
        | crate::catalog::Preset::Reader
        | crate::catalog::Preset::Session
        | crate::catalog::Preset::Dreamer => Role::Delegated,
    };
    let row = Row {
        session: route.session.clone(),
        agent_id: agent.to_owned(),
        role,
    };
    let now = now_ms();
    #[cfg(test)]
    tests::setup_queued();
    writer.run(Box::new(move |conn| {
        let Some(conn) = conn else { return };
        if let Err(error) = rows::insert(conn, &row, now) {
            tracing::warn!(session = %row.session.session, %error, "ck-mc: retire: recording a session's agent failed; it is recorded at its next load");
        }
    }));
}

/// [`Host`] over the module's stores, move journal and workers.
pub(crate) struct ModuleHost {
    pub writer: ContextWriter,
    /// The path of `mc.db`.
    pub context_db: std::path::PathBuf,
    pub store: Option<Arc<crate::store::Store>>,
    pub gate: Arc<crate::agent_data::gate::Gate>,
    pub stop: Box<dyn Fn(&str) -> Stopped + Send + Sync>,
    pub discard: Box<dyn Fn(String) -> Discarding + Send + Sync>,
    pub journal: Arc<crate::agent_data::Journal>,
}

impl Host for ModuleHost {
    fn write(&self, job: crate::search::background::ContextJob) -> bool {
        self.writer.run(job)
    }

    fn frozen(&self, session: &str) -> bool {
        // A chat already released to another computer is no longer served
        // here and its leftover rows go; any other move hold keeps it. The
        // look runs under the move journal's lock, after this retire's hold
        // was set: the order with an import is written at
        // `Journal::under_lock`.
        // A harness switch's check or move of the chat counts as a move
        // that holds it: the switch takes its hold under the same lock and
        // refuses a chat a retire holds, so only one of the two proceeds.
        self.journal.under_lock(|| {
            self.gate.switch_holds_chat_id(session)
                || match self.gate.check_moves_session(session) {
                    Ok(()) => false,
                    Err(gated) => gated.code != crate::agent_data::gate::SESSION_MOVED,
                }
        })
    }

    fn hold_deciding(&self, session: &str) -> bool {
        self.gate.try_hold_deciding(session)
    }

    fn hold(&self, session: &str, state: Retired) {
        self.gate.hold_retired(session, state);
    }

    fn release(&self, session: &str) {
        self.gate.release_retired(session);
    }

    fn stop(&self, session: &str) -> Stopped {
        (self.stop)(session)
    }

    fn clear_sessions_db(&self, runner: &str, harness: &str, session: &str) -> Result<u64, String> {
        match &self.store {
            Some(store) => {
                store.clear_session_overwriting(&SessionRef::new(runner, harness, session))
            }
            None => Ok(0),
        }
    }

    fn remove_kept_files(&self, harness: Option<&str>, session: &str) -> Result<(), String> {
        crate::agent_data::source::remove_kept(&self.journal, harness, session)?;
        crate::context_db::damaged_summaries::remove(&self.context_db, harness, session)
    }

    fn holders(&self, session: &str) -> Result<Vec<(String, String)>, String> {
        match &self.store {
            Some(store) => store.session_holders(session),
            None => Ok(Vec::new()),
        }
    }

    fn unknown_session_tables(&self) -> Result<Vec<String>, String> {
        match &self.store {
            Some(store) => store.unknown_tables(),
            None => Ok(Vec::new()),
        }
    }

    fn reset_sessions_log(&self) -> Result<wal::Reset, String> {
        match &self.store {
            Some(store) => store.reset_log(),
            None => Ok(wal::Reset::NoLog),
        }
    }

    fn discard(&self, session_ref: String) -> Discarding {
        (self.discard)(session_ref)
    }

    fn imports(&self) -> crate::agent_data::journal::Imports {
        self.journal.activated_imports()
    }

    fn streamed(&self, names: &[(String, String)]) -> Vec<SessionRef> {
        self.journal.streamed(names)
    }
}
