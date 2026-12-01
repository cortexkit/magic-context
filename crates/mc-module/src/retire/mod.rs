//! Deleting a retired agent's chat data.
//!
//! When an agent is retired, Magic Context removes what it stores of that
//! agent's chats on this computer, whole: every row the list in [`tables`]
//! covers in `context.db`, and the chat's state in `sessions.db`. Project
//! memories, promoted primers and smart notes belong to the project and
//! stay. A merge only moves the chats to the agent it was merged into.
//!
//! Which chats are the agent's comes from two exact sources and no others:
//! the stamp a chat's Setup records ([`record_setup`]), and Entorhinal's
//! list of the agent's chats (`agent.sessions`), read when the retire is
//! proven. A chat is deleted only when everything stored under its chat id
//! is the retired agent's ([`decide`]); otherwise it is left stored, whole.
//! A deleted chat id is closed on this computer for ever: Setup, moves in
//! and moves out are refused.
//!
//! The check ([`Retire::run`]) asks Entorhinal (`agent.resolve`) about every
//! agent [`Retire::agents_to_ask`] names, at start and whenever Entorhinal's
//! agent-identity marker changes. Deleting needs two `retired` answers a
//! minute apart: a registry that is still catching up with the shared log
//! can answer wrongly for a moment, and a deletion can't be undone. Any
//! other answer, an error, a timeout or an answer that does not hang
//! together deletes nothing.

pub(crate) mod decide;
pub(crate) mod delete;
pub(crate) mod fence;
pub(crate) mod rescore;
pub(crate) mod rows;
pub(crate) mod scrub;
pub(crate) mod tables;
pub(crate) mod wire;

#[cfg(test)]
pub(crate) mod tests;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::Connection;
use tokio::sync::{oneshot, Notify};

use crate::agent_data::gate::Retired;
use crate::search::background::ContextWriter;
use rows::{Role, Row};
use wire::{Registry, Resolution};

/// How long after the first `gone`/`deleted` answer the agent is asked again
/// before anything is deleted.
pub(crate) const REPEAT_AFTER: Duration = Duration::from_secs(60);

/// The marker in Entorhinal's `entorhinal.changes` bucket that changes with
/// every agent-identity change, a retire or merge among them.
pub(crate) const AGENTS_MARKER: &str = "agents";

/// What a retire reaches outside `context.db` and Entorhinal.
pub(crate) trait Host: Send + Sync + 'static {
    /// Queue `job` on the background writer's connection to `context.db`.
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
    /// The chats with this id in `sessions.db`: `(runner, harness)`.
    fn holders(&self, session: &str) -> Result<Vec<(String, String)>, String>;
    /// The tables of `sessions.db` this build does not know.
    fn unknown_session_tables(&self) -> Result<Vec<String>, String>;
    /// Ask Engram to discard this module's stream in a session
    /// (`session.discard {sessionRef}`): the reply's result, or the refusal.
    fn discard(&self, session_ref: String) -> Discarding;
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
/// session door is not serving.
const DISCARD_RETRY: &[&str] = &["trim_cut_reserved", "lease_acquiring", "unavailable"];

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
            None => Err("context.db could not be opened".into()),
        });
    }));
    if !queued {
        return Err("the background writer has stopped".into());
    }
    answer
        .await
        .map_err(|_| "the background writer dropped the job".to_owned())?
}

/// Wall-clock milliseconds, as the retire's tables keep times.
pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

/// One process's first `retired` answer about an agent: when it came, on
/// the process's monotonic clock, and which sighting it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sighting {
    id: u64,
    at: tokio::time::Instant,
}

/// The check: one at a time, woken at start and by each change of the
/// agent-identity marker, with changes during a check folded into one more.
///
/// Deleting needs two `retired` answers at least [`REPEAT_AFTER`] apart, both
/// seen by this process and timed on its monotonic clock. The sightings live
/// in memory only: the wall-clock time stored in `session_agent.gone_seen_at`
/// is shown to people and never decides, because a wall clock can jump. A
/// restart therefore starts every proof over. Any other answer (live,
/// unknown, merged, an error, a timeout, an answer that does not decode)
/// forgets the sighting, so a deletion then needs a fresh pair.
pub(crate) struct Retire<R, H> {
    pub(crate) registry: R,
    pub(crate) host: H,
    wake: Notify,
    /// A full check is due.
    full: AtomicBool,
    /// Repeat questions that are due: the agent and the sighting the timer
    /// was set for.
    repeats: Mutex<BTreeSet<(String, u64)>>,
    /// The current sighting of each agent this process saw retired.
    sightings: Mutex<HashMap<String, Sighting>>,
    next_sighting: AtomicU64,
    /// Agents already warned about since start.
    warned: Mutex<HashSet<String>>,
    /// The list of retired agents was found unreadable since start.
    list_warned: AtomicBool,
    /// An Engram discard got an answer this build does not know since start.
    discard_warned: AtomicBool,
    repeat_after: Duration,
    /// Wall-clock milliseconds, for the displayed `gone_seen_at` only.
    clock: Box<dyn Fn() -> i64 + Send + Sync>,
}

/// Whether `agent` is a usable agent id: not empty and not only blanks. An
/// unusable id is never recorded, asked about or deleted for.
pub(crate) fn usable_agent(agent: &str) -> bool {
    !agent.trim().is_empty()
}

impl<R: Registry, H: Host> Retire<R, H> {
    pub(crate) fn new(registry: R, host: H) -> Arc<Self> {
        Self::with_clock(registry, host, REPEAT_AFTER, Box::new(now_ms))
    }

    pub(crate) fn with_clock(
        registry: R,
        host: H,
        repeat_after: Duration,
        clock: Box<dyn Fn() -> i64 + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new(Self {
            registry,
            host,
            wake: Notify::new(),
            full: AtomicBool::new(false),
            repeats: Mutex::default(),
            sightings: Mutex::default(),
            next_sighting: AtomicU64::new(1),
            warned: Mutex::default(),
            list_warned: AtomicBool::new(false),
            discard_warned: AtomicBool::new(false),
            repeat_after,
            clock,
        })
    }

    /// Ask Engram to discard this module's stream in every session of a
    /// deleted chat that still waits for it. A discard never blocks or undoes
    /// the local delete: one refused or unanswered stays pending and is asked
    /// again at the next start or marker change. A session where this module
    /// wrote no stream answers success with floor 0, so no record of which
    /// sessions have a stream is kept.
    pub(crate) async fn discard_pending(&self) {
        let pending = match on_writer(&self.host, |conn| {
            rows::pending_discards(conn).map_err(|e| e.to_string())
        })
        .await
        {
            Ok(pending) => pending,
            Err(error) => {
                tracing::warn!(%error, "ck-mc: retire: reading the Engram discards still to do failed; they are tried at the next check");
                return;
            }
        };
        for (session, refs) in pending {
            for session_ref in refs {
                let answer =
                    tokio::time::timeout(DISCARD_BUDGET, self.host.discard(session_ref.clone()))
                        .await
                        .unwrap_or_else(|_| {
                            Err(crate::client::DoorRefusal::unavailable("no answer in time"))
                        });
                match discard_outcome(&answer) {
                    Discard::Done => {
                        let (session, session_ref) = (session.clone(), session_ref.clone());
                        let _ = on_writer(&self.host, move |conn| {
                            rows::discarded(conn, &session, &session_ref).map_err(|e| e.to_string())
                        })
                        .await;
                    }
                    Discard::Later => {}
                    Discard::Unrecognised(why) => {
                        if !self.discard_warned.swap(true, Ordering::SeqCst) {
                            tracing::warn!(session = %session, reason = %why, "ck-mc: retire: Engram did not discard a deleted chat's stream and gave an answer this build does not know; it stays pending and is asked again at the next start or change");
                        }
                    }
                }
            }
        }
    }

    /// Entorhinal's agent-identity marker changed: check again. A change
    /// while a check runs causes exactly one more.
    pub(crate) fn bump(&self) {
        self.full.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }

    /// A check at start, then a check after each change of the marker, for
    /// as long as the module runs.
    pub(crate) async fn run(self: Arc<Self>) {
        // A delete a restart cut off is finished first: its chat is fenced
        // and must not stay half deleted.
        self.resume().await;
        self.bump();
        loop {
            self.wake.notified().await;
            self.step().await;
        }
    }

    /// The work one wake-up asks for: a full check when one is due, then
    /// the repeat questions that are due.
    pub(crate) async fn step(self: &Arc<Self>) {
        if self.full.swap(false, Ordering::SeqCst) {
            self.check().await;
        }
        let repeats = std::mem::take(&mut *self.repeats.lock().expect("retire repeats"));
        for (agent, sighting) in repeats {
            self.repeat(&agent, sighting).await;
        }
    }

    /// Ask about every agent [`Self::agents_to_ask`] names once, and about
    /// every agent a merge moves chats to in this pass.
    pub(crate) async fn check(self: &Arc<Self>) {
        // A delete cut off by a restart or an error is finished first.
        self.resume().await;
        self.discard_pending().await;
        let agents = match self.agents_to_ask().await {
            Ok(agents) => agents,
            Err(error) => {
                tracing::warn!(%error, "ck-mc: retire: reading the recorded agents failed; the check runs again at the next change or start");
                return;
            }
        };
        let mut asked: HashSet<String> = HashSet::new();
        let marked: HashSet<String> = agents
            .iter()
            .filter(|(_, gone_seen_at)| gone_seen_at.is_some())
            .map(|(agent, _)| agent.clone())
            .collect();
        let listed: HashSet<String> = agents.iter().map(|(agent, _)| agent.clone()).collect();
        let mut queue: std::collections::VecDeque<String> = agents
            .into_iter()
            .map(|(agent, _)| agent)
            .filter(|agent| usable_agent(agent))
            .collect();
        while let Some(agent) = queue.pop_front() {
            if !asked.insert(agent.clone()) {
                continue;
            }
            let answer = self.registry.resolve(&agent).await;
            // An agent a merge just named may carry a stored mark of its own.
            let stored = marked.contains(&agent) || !listed.contains(&agent);
            if let Some(into) = self.act(&agent, answer, None, stored).await {
                // Chats merged into another agent are that agent's now: ask
                // about it in this pass, so chats merged into an agent that
                // is already retired do not wait for an unrelated check.
                queue.push_back(into);
            }
        }
    }

    /// The question a minute after the first `retired` answer of sighting
    /// `sighting`. It does nothing unless that sighting is still the current
    /// one: a sighting forgotten or replaced since has its own timer.
    pub(crate) async fn repeat(self: &Arc<Self>, agent: &str, sighting: u64) {
        if self.current(agent).map(|current| current.id) != Some(sighting) {
            return;
        }
        let answer = self.registry.resolve(agent).await;
        if let Some(into) = self.act(agent, answer, Some(sighting), true).await {
            let answer = self.registry.resolve(&into).await;
            self.act(&into, answer, None, true).await;
        }
    }

    fn current(&self, agent: &str) -> Option<Sighting> {
        self.sightings
            .lock()
            .expect("retire sightings")
            .get(agent)
            .copied()
    }

    /// Forget this process's sighting of `agent` and, when one may be
    /// stored (`stored`), the stored time of it.
    async fn forget(&self, agent: &str, stored: bool) {
        let had = self
            .sightings
            .lock()
            .expect("retire sightings")
            .remove(agent)
            .is_some();
        let owned = agent.to_owned();
        let cleared = if had || stored {
            on_writer(&self.host, move |conn| {
                rows::clear_gone(conn, &owned).map_err(|e| e.to_string())
            })
            .await
            .unwrap_or(0)
        } else {
            0
        };
        if had || cleared > 0 {
            tracing::info!(agent = %agent, "ck-mc: retire: an agent seen retired no longer answers retired; nothing is deleted and the proof starts over");
        }
    }

    /// Act on one answer about `agent`. `repeat` names the sighting a repeat
    /// question was asked for; `stored` says the store may hold a sighting
    /// time to clear. Returns the agent the chats were merged into, when
    /// they were.
    async fn act(
        self: &Arc<Self>,
        agent: &str,
        answer: Resolution,
        repeat: Option<u64>,
        stored: bool,
    ) -> Option<String> {
        let owned = agent.to_owned();
        // A merge into an empty or blank id names no agent: no usable answer.
        let answer = match answer {
            Resolution::Merged(into) if !usable_agent(&into) => {
                Resolution::Failed("merged into an empty agent id".into())
            }
            answer => answer,
        };
        match answer {
            Resolution::Deleted => {}
            Resolution::Live => {
                self.forget(agent, stored).await;
                return None;
            }
            Resolution::Merged(into) => {
                self.forget(agent, stored).await;
                let moved = on_writer(&self.host, {
                    let into = into.clone();
                    move |conn| rows::repoint(conn, &owned, &into).map_err(|e| e.to_string())
                })
                .await;
                tracing::info!(
                    agent = %agent,
                    merged_into = %into,
                    sessions = %moved.as_ref().map_or(0, |count| *count),
                    "ck-mc: retire: an agent was merged; its sessions now belong to the agent it was merged into"
                );
                return moved.is_ok().then_some(into);
            }
            Resolution::Unknown => {
                self.forget(agent, stored).await;
                if self
                    .warned
                    .lock()
                    .expect("retire warnings")
                    .insert(agent.to_owned())
                {
                    tracing::warn!(agent = %agent, "ck-mc: retire: Entorhinal here does not know an agent the module recorded; nothing is deleted for it");
                }
                return None;
            }
            Resolution::Failed(reason) => {
                self.forget(agent, stored).await;
                if self
                    .warned
                    .lock()
                    .expect("retire warnings")
                    .insert(agent.to_owned())
                {
                    tracing::warn!(agent = %agent, %reason, "ck-mc: retire: Entorhinal gave no usable answer about an agent; nothing is deleted for it");
                }
                return None;
            }
        }
        // A `retired` answer.
        let now = tokio::time::Instant::now();
        let current = self.current(agent);
        match current {
            Some(sighting)
                if now.duration_since(sighting.at) >= self.repeat_after
                    && repeat.is_none_or(|id| id == sighting.id) =>
            {
                self.delete_agent(agent).await;
            }
            Some(_) => {
                // Seen less than a minute ago: its own timer asks again.
            }
            None => {
                let sighting = Sighting {
                    id: self.next_sighting.fetch_add(1, Ordering::SeqCst),
                    at: now,
                };
                self.sightings
                    .lock()
                    .expect("retire sightings")
                    .insert(agent.to_owned(), sighting);
                let shown = (self.clock)();
                let _ = on_writer(&self.host, move |conn| {
                    rows::mark_gone(conn, &owned, shown).map_err(|e| e.to_string())
                })
                .await;
                tracing::info!(agent = %agent, "ck-mc: retire: Entorhinal reports an agent retired; asking again in a minute before deleting its chats");
                self.schedule(agent, sighting);
            }
        }
        None
    }

    /// Ask about `agent` again once `sighting` is a minute old.
    fn schedule(self: &Arc<Self>, agent: &str, sighting: Sighting) {
        let this = Arc::clone(self);
        let agent = agent.to_owned();
        let deadline = sighting.at + self.repeat_after;
        tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            this.repeats
                .lock()
                .expect("retire repeats")
                .insert((agent, sighting.id));
            this.wake.notify_one();
        });
    }
    /// The agents the check asks about: the agents chats here are stamped
    /// for, and the agents Entorhinal's fleet-wide identity list names
    /// retired (`gone`, reason `deleted`), less those whose retire is
    /// settled here. This decides only who gets an `agent.resolve`: whose
    /// chat is whose still comes only from stamps and the agent's listing,
    /// read once the retire is proven. When the list can't be read in full,
    /// the stamps alone are asked about and the next check reads it again.
    pub(crate) async fn agents_to_ask(&self) -> Result<Vec<(String, Option<i64>)>, String> {
        let mut agents = on_writer(&self.host, |conn| {
            rows::stamped_agents(conn).map_err(|error| error.to_string())
        })
        .await?;
        match self.registry.gone_list().await {
            Ok(gone) => {
                let known: HashSet<String> =
                    agents.iter().map(|(agent, _)| agent.clone()).collect();
                let gone: Vec<String> = gone
                    .into_iter()
                    .filter(|(agent, why)| {
                        *why == wire::ListedGone::Deleted
                            && usable_agent(agent)
                            && !known.contains(agent)
                    })
                    .map(|(agent, _)| agent)
                    .collect();
                let unsettled = on_writer(&self.host, move |conn| {
                    let mut unsettled = Vec::new();
                    for agent in gone {
                        if !rows::settled(conn, &agent).map_err(|e| e.to_string())? {
                            unsettled.push(agent);
                        }
                    }
                    Ok(unsettled)
                })
                .await?;
                agents.extend(unsettled.into_iter().map(|agent| (agent, None)));
            }
            Err(error) => {
                if !self.list_warned.swap(true, Ordering::SeqCst) {
                    tracing::info!(%error, "ck-mc: retire: Entorhinal's list of retired agents could not be read; only agents with chats stamped here are checked");
                }
            }
        }
        Ok(agents)
    }

    /// Retire `agent`, which Entorhinal answered retired twice: read the
    /// complete list of its chats, and of the chats of every agent merged
    /// into it (a merge writes no binding, so their chats stay listed under
    /// them), then decide and delete each candidate chat (listed, or stamped
    /// here for `agent`). Nothing is deleted when a list of chats can't be
    /// read to its end. The agent's retire is settled here once every
    /// candidate is deleted or left stored and the fleet's list of gone
    /// agents was read in full in the same round, so no merged predecessor
    /// was missed; the check then stops asking about it.
    pub(crate) async fn delete_agent(self: &Arc<Self>, agent: &str) {
        // The sighting stays: a chat a move holds is deleted by a later
        // `retired` answer in this process, and any other answer forgets it.
        let (predecessors, fleet_read) = match self.registry.gone_list().await {
            Ok(gone) => match merged_into(&gone, agent) {
                Ok(predecessors) => (predecessors, true),
                Err(contradiction) => {
                    // Identity evidence that contradicts itself proves
                    // nothing about whose chats are whose.
                    tracing::warn!(agent = %agent, %contradiction, "ck-mc: retire: Entorhinal's list of gone agents contradicts itself about a retired agent's merges; nothing is deleted for it this round");
                    return;
                }
            },
            Err(_) => (Vec::new(), false),
        };
        let mut candidates: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for owner in std::iter::once(agent.to_owned()).chain(predecessors) {
            let listed = match wire::all_sessions(&self.registry, &owner).await {
                Ok(listed) => listed,
                Err(error) => {
                    tracing::warn!(agent = %agent, listed_for = %owner, %error, "ck-mc: retire: Entorhinal's list of a retired agent's chats could not be read in full; nothing is deleted for it this round");
                    return;
                }
            };
            for listed in listed {
                // A listed row with no chat id names no chat of this computer.
                if let Some(session) = listed.session {
                    let harnesses = candidates.entry(session).or_default();
                    harnesses.extend(listed.harness);
                }
            }
        }
        let owned = agent.to_owned();
        let stamped = match on_writer(&self.host, move |conn| {
            rows::stamped_sessions(conn, &owned).map_err(|e| e.to_string())
        })
        .await
        {
            Ok(stamped) => stamped,
            Err(error) => {
                tracing::warn!(agent = %agent, %error, "ck-mc: retire: reading a retired agent's stamped chats failed; nothing is deleted for it this round");
                return;
            }
        };
        for session in stamped {
            candidates.entry(session).or_default();
        }
        let mut settled = fleet_read;
        for (session, listed_harnesses) in candidates {
            match self.retire_chat(agent, &session, &listed_harnesses).await {
                Ok(Done::Settled) => {}
                Ok(Done::Later) => settled = false,
                Ok(Done::Contradicted) => {
                    // The rest of the round deletes nothing either.
                    settled = false;
                    break;
                }
                Err(error) => {
                    settled = false;
                    tracing::warn!(agent = %agent, session = %session, %error, "ck-mc: retire: a retired agent's chat could not be dealt with; it is tried again at the next check");
                }
            }
        }
        if settled {
            let owned = agent.to_owned();
            let now = now_ms();
            let _ = on_writer(&self.host, move |conn| {
                rows::settle(conn, &owned, now).map_err(|e| e.to_string())
            })
            .await;
        }
    }

    /// Whether agent `other` is now `agent`: Entorhinal answers it merged,
    /// directly or through a chain of merges, into `agent`. `None` when an
    /// answer could not be had (asked again in a later round).
    async fn merged_into_agent(&self, other: &str, agent: &str) -> Chain {
        let mut chain = MergeChain::new(other, agent);
        loop {
            let current = chain.current().to_owned();
            let fate = match self.registry.resolve(&current).await {
                Resolution::Merged(into) => Fate::Merged(into),
                Resolution::Failed(_) => Fate::Unanswered,
                Resolution::Live | Resolution::Unknown | Resolution::Deleted => Fate::Other,
            };
            if let Some(end) = chain.step(fate) {
                return end;
            }
        }
    }

    /// Finish every delete a restart or an error cut off. A chat in
    /// `deleting` was decided and is partly deleted and fenced: it is
    /// finished without asking again.
    pub(crate) async fn resume(self: &Arc<Self>) {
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
        for (session, agent) in deleting {
            if let Err(error) = self.finish(&agent, &session).await {
                tracing::warn!(agent = %agent, session = %session, %error, "ck-mc: retire: finishing a chat's delete failed; it is tried again at the next check");
            }
        }
    }

    /// Decide about chat id `session` of `agent` and act: hold it, drain its
    /// running work, decide (in one store transaction that writes the
    /// decision), then delete it whole or release it.
    async fn retire_chat(
        self: &Arc<Self>,
        agent: &str,
        session: &str,
        listed_harnesses: &BTreeSet<String>,
    ) -> Result<Done, String> {
        let decided = {
            let session = session.to_owned();
            on_writer(&self.host, move |conn| {
                rows::decided(conn, &session).map_err(|e| e.to_string())
            })
            .await?
        };
        match decided {
            Some((state, _)) if state == "deleting" => {
                self.finish(agent, session).await?;
                return Ok(Done::Settled);
            }
            // Deleted or left stored, for this agent or another: decided.
            Some(_) => return Ok(Done::Settled),
            None => {}
        }
        // 1. Hold the chat id: from here no Setup, notice or move starts for
        // it under any runner or harness. A move's prepare working on it
        // keeps it; it is tried again at a later check.
        if !self.host.hold_deciding(session) {
            return Ok(Done::Later);
        }
        if self.host.frozen(session) {
            self.host.release(session);
            tracing::info!(agent = %agent, session = %session, "ck-mc: retire: a move holds a retired agent's chat; it is dealt with at a later check");
            return Ok(Done::Later);
        }
        // 2. Drain the work already admitted for it.
        self.host.stop(session).await;
        // 3. Every other agent a stamp or row of the chat names may be one
        // merged into this one: Entorhinal is asked now, under the hold, so
        // the decision never rests on an answer from before it.
        let others = {
            let (session, agent) = (session.to_owned(), agent.to_owned());
            on_writer(&self.host, move |conn| {
                decide::other_agents(conn, &session, &agent).map_err(|e| e.to_string())
            })
            .await
        };
        let others = match others {
            Ok(others) => others,
            Err(error) => {
                self.host.release(session);
                return Err(error);
            }
        };
        let mut same = BTreeSet::new();
        for other in others {
            match self.merged_into_agent(&other, agent).await {
                Chain::Reaches => {
                    same.insert(other);
                }
                Chain::Elsewhere => {}
                Chain::Contradiction(contradiction) => {
                    self.host.release(session);
                    tracing::warn!(agent = %agent, session = %session, other = %other, %contradiction, "ck-mc: retire: Entorhinal's answers about another agent a retired agent's chat names contradict themselves; nothing more is deleted for it this round");
                    return Ok(Done::Contradicted);
                }
                Chain::Unanswered => {
                    // No answer about it today: nothing is decided, and a
                    // later round asks again.
                    self.host.release(session);
                    tracing::info!(agent = %agent, session = %session, other = %other, "ck-mc: retire: Entorhinal gave no usable answer about another agent a retired agent's chat names; it is decided at a later check");
                    return Ok(Done::Later);
                }
            }
        }
        // 4. Decide, and write the decision in one transaction.
        let holders = match self.host.holders(session) {
            Ok(holders) => holders,
            Err(error) => {
                self.host.release(session);
                return Err(error);
            }
        };
        // A table of sessions.db this build does not know may hold the chat's
        // state, which its delete would leave behind.
        let sessions_unknown = match self.host.unknown_session_tables() {
            Ok(unknown) => unknown,
            Err(error) => {
                self.host.release(session);
                return Err(error);
            }
        };

        let decision = {
            let (session, agent) = (session.to_owned(), agent.to_owned());
            let listed = listed_harnesses.clone();
            let now = now_ms();
            on_writer(&self.host, move |conn| {
                let mut refs: BTreeSet<String> = holders
                    .iter()
                    .map(|(runner, harness)| engram_ref(runner, harness, &session))
                    .collect();
                let mut held: BTreeSet<String> =
                    holders.into_iter().map(|(_, harness)| harness).collect();
                held.extend(decide::context_harnesses(conn, &session).map_err(|e| e.to_string())?);
                let tx = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| e.to_string())?;
                let decision = if !sessions_unknown.is_empty() {
                    decide::Decision::LeaveStored(decide::UNKNOWN_TABLE)
                } else {
                    decide::decide(&tx, &session, &agent, &same, &listed, &held)
                        .map_err(|e| e.to_string())?
                };
                // Which tables, by name, so the log says what to add.
                let unknown: Vec<String> =
                    if decision == decide::Decision::LeaveStored(decide::UNKNOWN_TABLE) {
                        decide::unknown_tables(&tx)
                            .map_err(|e| e.to_string())?
                            .into_iter()
                            .map(|table| format!("context.{table}"))
                            .chain(
                                sessions_unknown
                                    .iter()
                                    .map(|table| format!("sessions.{table}")),
                            )
                            .collect()
                    } else {
                        Vec::new()
                    };
                match decision {
                    decide::Decision::Delete => {
                        rows::begin_delete(&tx, &session, &agent, now)
                            .map_err(|e| e.to_string())?;
                        // Engram is asked to discard this module's stream in
                        // every session the chat was held in, once it is
                        // deleted ([`Retire::discard_pending`]).
                        refs.extend(
                            rows::stamps(&tx, &session)
                                .map_err(|e| e.to_string())?
                                .into_iter()
                                .map(|(runner, harness, _)| {
                                    engram_ref(&runner, &harness, &session)
                                }),
                        );
                        let refs: Vec<String> = refs.into_iter().collect();
                        rows::record_discards(&tx, &session, &refs).map_err(|e| e.to_string())?;
                    }
                    decide::Decision::LeaveStored(reason) => {
                        rows::leave_stored(&tx, &session, &agent, reason, now)
                            .map_err(|e| e.to_string())?;
                    }
                }
                tx.commit().map_err(|e| e.to_string())?;
                Ok((decision, unknown))
            })
            .await
        };
        let (decision, unknown) = match decision {
            Ok(decided) => decided,
            Err(error) => {
                self.host.release(session);
                return Err(error);
            }
        };
        match decision {
            decide::Decision::LeaveStored(reason) => {
                self.host.release(session);
                if unknown.is_empty() {
                    tracing::info!(agent = %agent, session = %session, reason = %reason, "ck-mc: retire: a retired agent's chat was left stored, whole: not everything stored under its id could be shown to be that agent's");
                } else {
                    tracing::info!(agent = %agent, session = %session, reason = %reason, unknown_tables = %unknown.join(","), "ck-mc: retire: a retired agent's chat was left stored, whole: a store holds tables this build does not know");
                }
                Ok(Done::Settled)
            }
            decide::Decision::Delete => {
                self.host.hold(session, Retired::Deleting);
                self.finish(agent, session).await?;
                Ok(Done::Settled)
            }
        }
    }

    /// Delete chat id `session`, already `deleting`, whole: its `context.db`
    /// rows, then its state in `sessions.db` under every runner and harness,
    /// then mark it `deleted`. Every step can run again.
    async fn finish(self: &Arc<Self>, agent: &str, session: &str) -> Result<(), String> {
        let started = Instant::now();
        self.host.hold(session, Retired::Deleting);
        self.host.stop(session).await;
        let removed = {
            let (session, agent) = (session.to_owned(), agent.to_owned());
            on_writer(&self.host, move |conn| {
                delete::delete_session(
                    conn,
                    delete::Target {
                        session: &session,
                        agent: &agent,
                    },
                )
            })
            .await?
        };
        let mut state_rows = 0;
        for (runner, harness) in self.host.holders(session)? {
            state_rows += self.host.clear_sessions_db(&runner, &harness, session)?;
        }
        let fenced = {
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
            excerpts_cleared = removed.excerpts,
            copies_cleared = removed.scrubbed,
            sessions_rows = state_rows,
            transactions = removed.transactions,
            longest_transaction_ms = removed.longest.as_millis() as u64,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "ck-mc: retire: deleted a retired agent's chat data for one chat"
        );
        // Engram's discards for this chat were recorded with the decision
        // to delete it; the next check (at start or when Entorhinal's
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
        Err(refusal) => {
            Discard::Unrecognised(format!("refused {}: {}", refusal.code, refusal.message))
        }
    }
}

/// How many merges a chain from one agent to another may take.
const MERGE_STEPS: usize = 8;

/// One agent's fate, as one source of identity answers it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Fate {
    Merged(String),
    /// Live, archived, unknown or retired on its own: not merged.
    Other,
    /// No usable answer.
    Unanswered,
}

/// Where a chain of merges from one agent leads, relative to a retired one.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Chain {
    /// It ends at the retired agent: that agent's rows are the retired one's.
    Reaches,
    /// It ends at another agent, or is longer than [`MERGE_STEPS`].
    Elsewhere,
    /// An answer was missing: ask again in a later round.
    Unanswered,
    /// It comes back to an agent it passed (a cycle): the evidence
    /// contradicts itself and proves nothing, so the round deletes nothing
    /// more.
    Contradiction(String),
}

/// Following one chain of merges toward a retired agent, one answer at a
/// time. The same walk serves the fleet list (whose chats are candidates)
/// and `agent.resolve` (whose rows count as the retired agent's), so both
/// sides treat a cycle alike.
pub(crate) struct MergeChain {
    agent: String,
    current: String,
    seen: HashSet<String>,
    steps: usize,
}

impl MergeChain {
    pub(crate) fn new(start: &str, agent: &str) -> Self {
        Self {
            agent: agent.to_owned(),
            current: start.to_owned(),
            seen: HashSet::from([start.to_owned()]),
            steps: 0,
        }
    }

    /// The agent whose fate is asked next.
    pub(crate) fn current(&self) -> &str {
        &self.current
    }

    /// Take the current agent's fate; `Some` once the chain has ended.
    pub(crate) fn step(&mut self, fate: Fate) -> Option<Chain> {
        match fate {
            Fate::Merged(into) if into == self.agent => Some(Chain::Reaches),
            Fate::Merged(into) if !self.seen.insert(into.clone()) => Some(Chain::Contradiction(
                format!("the merges from {} come back to {into}", self.current),
            )),
            Fate::Merged(into) => {
                self.steps += 1;
                if self.steps >= MERGE_STEPS {
                    return Some(Chain::Elsewhere);
                }
                self.current = into;
                None
            }
            Fate::Other => Some(Chain::Elsewhere),
            Fate::Unanswered => Some(Chain::Unanswered),
        }
    }
}

/// The agents `gone` names as merged, directly or through a chain, into
/// `agent`: those whose chats a retire of `agent` covers. `Err` when the
/// list contradicts itself: an agent listed twice with different fates,
/// `agent` itself listed as merged, or a chain that cycles.
pub(crate) fn merged_into(
    gone: &[(String, wire::ListedGone)],
    agent: &str,
) -> Result<Vec<String>, String> {
    let mut fates: HashMap<&str, &wire::ListedGone> = HashMap::new();
    for (id, why) in gone {
        if let Some(earlier) = fates.insert(id.as_str(), why) {
            if earlier != why {
                return Err(format!("{id} is listed with two fates"));
            }
        }
    }
    if matches!(fates.get(agent), Some(wire::ListedGone::Merged(_))) {
        return Err(format!(
            "{agent} is listed as merged although it was answered retired"
        ));
    }
    let mut found = BTreeSet::new();
    for (id, why) in &fates {
        if !matches!(why, wire::ListedGone::Merged(_)) || *id == agent || !usable_agent(id) {
            continue;
        }
        let mut chain = MergeChain::new(id, agent);
        let end = loop {
            let fate = match fates.get(chain.current()) {
                Some(wire::ListedGone::Merged(into)) => Fate::Merged(into.clone()),
                _ => Fate::Other,
            };
            if let Some(end) = chain.step(fate) {
                break end;
            }
        };
        match end {
            Chain::Reaches => {
                found.insert((*id).to_owned());
            }
            Chain::Contradiction(why) => return Err(why),
            Chain::Elsewhere | Chain::Unanswered => {}
        }
    }
    Ok(found.into_iter().collect())
}

/// How dealing with one chat ended.
enum Done {
    /// Deleted, left stored, or decided before.
    Settled,
    /// A move holds it, or a move's prepare is working on it: later.
    Later,
    /// Identity answers about it contradict themselves: this round deletes
    /// nothing more.
    Contradicted,
}

/// Record, once per loaded chat, which agent it belongs to: the agent the
/// route's scope names (the stamp), with the chat's role from its preset.
/// The row is written by the background writer, so Setup waits for nothing.
/// A chat id a retire closed is refused at Setup and never gets here; a
/// chat whose memory context says Entorhinal reported its agent gone is not
/// recorded either.
pub(crate) fn record_setup(
    writer: Option<&ContextWriter>,
    route: &crate::route::Route,
    session: &mut crate::session::Session,
) {
    if !session.take_agent_record() {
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
    let role = match session.preset() {
        crate::catalog::Preset::Head => Role::Head,
        // Workers, readers and dreamer children are started on the agent's
        // behalf.
        crate::catalog::Preset::Worker
        | crate::catalog::Preset::Reader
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
    pub store: Option<Arc<crate::store::Store>>,
    pub gate: Arc<crate::agent_data::gate::Gate>,
    pub stop: Box<dyn Fn(&str) -> Stopped + Send + Sync>,
    pub discard: Box<dyn Fn(String) -> Discarding + Send + Sync>,
}

impl Host for ModuleHost {
    fn write(&self, job: crate::search::background::ContextJob) -> bool {
        self.writer.run(job)
    }

    fn frozen(&self, session: &str) -> bool {
        // A chat already released to another computer is no longer served
        // here and its leftover rows go; any other move hold keeps it.
        match self.gate.check_moves_session(session) {
            Ok(()) => false,
            Err(gated) => gated.code != crate::agent_data::gate::SESSION_MOVED,
        }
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
            Some(store) => store.clear_session_counted(&SessionRef::new(runner, harness, session)),
            None => Ok(0),
        }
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

    fn discard(&self, session_ref: String) -> Discarding {
        (self.discard)(session_ref)
    }
}
