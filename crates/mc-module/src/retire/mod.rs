//! Deleting a retired agent's chat data.
//!
//! When an agent is retired, Magic Context removes what it
//! stores of that agent's chats on this computer: every row keyed by each
//! of its sessions in `context.db` ([`tables`] says which go and which stay)
//! and in `sessions.db`. Project memories, promoted primers and smart notes
//! belong to the project and stay. A merge only moves the sessions to the
//! agent it was merged into.
//!
//! Which agent a session belongs to is recorded here (`session_agent`), at
//! the session's Setup ([`record_setup`]) and, once per store, for the
//! sessions that existed before ([`attribution`]), so deleting does not
//! depend on how long Entorhinal keeps its own list of an agent's sessions.
//!
//! The check ([`Retire::run`]) asks Entorhinal (`agent.resolve`) about every
//! recorded agent at start and whenever Entorhinal's agent-identity marker
//! changes. Deleting needs two `gone`/`deleted` answers a minute apart: a
//! registry that is still catching up with the shared log can answer wrongly
//! for a moment, and a deletion can't be undone. Any other answer, an
//! error, a timeout or an answer that does not hang together deletes
//! nothing.

pub(crate) mod attribution;
pub(crate) mod delete;
pub(crate) mod fence;
pub(crate) mod rescore;
pub(crate) mod rows;
pub(crate) mod scrub;
pub(crate) mod tables;
pub(crate) mod wire;

#[cfg(test)]
mod tests;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::Connection;
use tokio::sync::{oneshot, Notify};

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
    /// Whether an unfinished move holds the chat (frozen, staged or being
    /// installed), or the move journal can't be read.
    fn frozen(&self, session: &SessionRef) -> bool;
    /// Refuse every surface for the chat from now on, without a store read:
    /// it is being deleted. `shared_rows` says the delete reaches the rows
    /// every runner of its harness and id shares.
    fn hold(&self, session: &SessionRef, shared_rows: bool);
    /// Serve the chat again (as a new chat): its delete has finished.
    fn release(&self, session: &SessionRef);
    /// Stop the chat's worker and wait until it and every summary or filing
    /// run it started have ended, so none of them writes after this returns.
    fn stop(&self, session: &SessionRef) -> Stopped;
    /// Delete the chat's rows in `sessions.db`; how many went.
    fn clear_sessions_db(&self, session: &SessionRef) -> Result<u64, String>;
    /// The chats with this id in `sessions.db`: `(runner, harness)`.
    fn holders(&self, session: &str) -> Result<Vec<(String, String)>, String>;
    /// The runners of every chat `sessions.db` holds, read at once.
    fn all_runners(&self) -> Result<SessionRunners, String>;
}

/// The wait [`Host::stop`] returns.
pub(crate) type Stopped = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// Runners by harness and session id.
pub(crate) type SessionRunners =
    std::collections::HashMap<(String, String), std::collections::BTreeSet<String>>;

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

/// Wall-clock milliseconds, as `session_agent` keeps times.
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
    repeat_after: Duration,
    /// Wall-clock milliseconds, for the displayed `gone_seen_at` only.
    clock: Box<dyn Fn() -> i64 + Send + Sync>,
}

/// Whether `agent` is a usable agent id: not empty and not only blanks. An
/// unusable id is never recorded, attributed, asked about or deleted.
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
            repeat_after,
            clock,
        })
    }

    /// Entorhinal's agent-identity marker changed: check again. A change
    /// while a check runs causes exactly one more.
    pub(crate) fn bump(&self) {
        self.full.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }

    /// The one-time attribution pass, then a check, then a check after each
    /// change of the marker, for as long as the module runs.
    pub(crate) async fn run(self: Arc<Self>) {
        // A delete a restart cut off is finished first: its chat is fenced
        // and must not stay half deleted.
        self.resume().await;
        attribution::run(&self.registry, &self.host).await;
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

    /// Ask about every recorded agent once, and about every agent a merge
    /// moves chats to in this pass.
    pub(crate) async fn check(self: &Arc<Self>) {
        // A delete cut off by a restart or an error is finished first.
        self.resume().await;
        let agents = match on_writer(&self.host, |conn| {
            rows::agents(conn).map_err(|error| error.to_string())
        })
        .await
        {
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

    /// Delete every chat recorded for `agent`, which Entorhinal answered
    /// retired twice. A chat a move holds is left for a later check.
    pub(crate) async fn delete_agent(self: &Arc<Self>, agent: &str) {
        // The sighting stays: a chat skipped here because a move holds it is
        // deleted by a later `retired` answer in this process, and any other
        // answer forgets the sighting.
        let owned = agent.to_owned();
        let sessions = match on_writer(&self.host, move |conn| {
            rows::sessions_of(conn, &owned).map_err(|e| e.to_string())
        })
        .await
        {
            Ok(sessions) => sessions,
            Err(error) => {
                tracing::warn!(agent = %agent, %error, "ck-mc: retire: reading a retired agent's sessions failed; they are deleted at the next check");
                return;
            }
        };
        for session in sessions {
            self.delete_one(agent, &session).await;
        }
    }

    /// Finish every delete a restart cut off. A chat in `deleting` was
    /// already proven retired and is partly deleted and fenced: it is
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
        for (session, agent, _) in deleting {
            self.delete_one(&agent, &session).await;
        }
    }

    async fn delete_one(self: &Arc<Self>, agent: &str, session: &SessionRef) {
        let session = &match self.context_only(session).await {
            Ok(Some(session)) => session,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(agent = %agent, harness = %session.harness, session = %session.session, %error, "ck-mc: retire: reading which runners hold a chat failed; it is deleted at a later check");
                return;
            }
        };
        if self.host.frozen(session) {
            tracing::info!(agent = %agent, runner = %session.runner, harness = %session.harness, session = %session.session, "ck-mc: retire: a move holds a retired agent's session; it is deleted at a later check");
            return;
        }
        if let Err(error) = self.delete_session(agent, session).await {
            tracing::warn!(agent = %agent, runner = %session.runner, harness = %session.harness, session = %session.session, %error, "ck-mc: retire: deleting a retired agent's session failed; it is finished at the next check");
        }
    }

    /// The chat to delete for `session`. A chat recorded under no runner
    /// (held only in `context.db` when it was attributed) that a real runner
    /// now holds in `sessions.db` is re-keyed to that runner first, and
    /// deleted under it; when several runners or recorded rows hold it, its
    /// own row is forgotten and theirs decide. `None` when nothing is left
    /// to delete under this row.
    async fn context_only(&self, session: &SessionRef) -> Result<Option<SessionRef>, String> {
        if !session.runner.is_empty() {
            return Ok(Some(session.clone()));
        }
        let runners: Vec<String> = self
            .host
            .holders(&session.session)?
            .into_iter()
            .filter(|(_, harness)| harness == &session.harness)
            .map(|(runner, _)| runner)
            .collect();
        if runners.is_empty() {
            return Ok(Some(session.clone()));
        }
        let key = session.clone();
        let rekeyed = on_writer(&self.host, move |conn| {
            let state = rows::state(conn, &key).map_err(|e| e.to_string())?;
            if state.as_deref() != Some("recorded") {
                // Already being deleted, or deleted: carry on under it.
                return Ok(Some(key));
            }
            if let [runner] = runners.as_slice() {
                if rows::rekey_context_only(conn, &key.harness, &key.session, runner)
                    .map_err(|e| e.to_string())?
                {
                    return Ok(Some(SessionRef::new(
                        runner.clone(),
                        key.harness,
                        key.session,
                    )));
                }
            }
            rows::forget_context_only(conn, &key.harness, &key.session)
                .map_err(|e| e.to_string())?;
            Ok(None)
        })
        .await?;
        Ok(rekeyed)
    }

    /// How far the chat's delete reaches ([`delete::Reach`]), from the
    /// other chats with the same id in `session_agent`, in `sessions.db` and
    /// in `context.db`'s rows keyed by harness.
    async fn reach(&self, session: &SessionRef) -> Result<delete::Reach, String> {
        let key = session.clone();
        let (recorded, other_harness_rows) = on_writer(&self.host, move |conn| {
            Ok((
                rows::sharing(conn, &key).map_err(|e| e.to_string())?,
                delete::other_harness_rows(conn, &key.harness, &key.session)?,
            ))
        })
        .await?;
        let mut sharing = recorded;
        sharing.extend(self.host.holders(&session.session)?.into_iter().filter(
            |(runner, harness)| !(runner == &session.runner && harness == &session.harness),
        ));
        if sharing
            .iter()
            .any(|(_, harness)| harness == &session.harness)
        {
            Ok(delete::Reach::Own)
        } else if !sharing.is_empty() || other_harness_rows {
            Ok(delete::Reach::Harness)
        } else {
            Ok(delete::Reach::All)
        }
    }

    /// Delete one chat: mark it `deleting` (fenced from then on), stop and
    /// wait for everything that writes for it, delete its rows in both
    /// stores, then mark it `deleted`. Each step can run again.
    async fn delete_session(
        self: &Arc<Self>,
        agent: &str,
        session: &SessionRef,
    ) -> Result<(), String> {
        let started = Instant::now();
        let resuming = {
            let key = session.clone();
            on_writer(&self.host, move |conn| {
                rows::state(conn, &key).map_err(|e| e.to_string())
            })
            .await?
                == Some("deleting".to_owned())
        };
        let reach = self.reach(session).await?;
        // Refuse every surface before the state is committed, so nothing is
        // served between the commit and the hold.
        self.host.hold(session, reach >= delete::Reach::Harness);
        // A move that froze the chat before the hold keeps it: the chat is
        // deleted at a later check. A move started after the hold refuses it.
        if !resuming && self.host.frozen(session) {
            self.host.release(session);
            return Ok(());
        }
        let begun = {
            let (key, agent) = (session.clone(), agent.to_owned());
            let now = now_ms();
            on_writer(&self.host, move |conn| {
                rows::begin_delete(conn, &key, &agent, reach as i64, now).map_err(|e| e.to_string())
            })
            .await
        };
        // A chat already being deleted stays held whatever happens here.
        match begun {
            Ok(true) => {}
            Ok(false) => {
                if !resuming {
                    self.host.release(session);
                }
                return Ok(());
            }
            Err(error) => {
                if !resuming {
                    self.host.release(session);
                }
                return Err(error);
            }
        }
        self.host.stop(session).await;
        let removed = {
            let (key, agent) = (session.clone(), agent.to_owned());
            on_writer(&self.host, move |conn| {
                delete::delete_session(
                    conn,
                    delete::Target {
                        harness: &key.harness,
                        session: &key.session,
                        agent: &agent,
                        reach,
                    },
                )
            })
            .await?
        };
        let state_rows = self.host.clear_sessions_db(session)?;
        let fenced = {
            let (key, agent) = (session.clone(), agent.to_owned());
            let now = now_ms();
            on_writer(&self.host, move |conn| {
                rows::finish_delete(conn, &key, &agent, now).map_err(|e| e.to_string())
            })
            .await?
        };
        self.host.release(session);
        if fenced > 0 {
            tracing::warn!(agent = %agent, runner = %session.runner, harness = %session.harness, session = %session.session, fenced_writes = fenced, "ck-mc: retire: writes reached a chat while it was being deleted and were dropped");
        }
        tracing::info!(
            agent = %agent,
            runner = %session.runner,
            harness = %session.harness,
            session = %session.session,
            reach = reach as i64,
            context_rows = removed.rows,
            excerpts_cleared = removed.excerpts,
            rows_kept_shared = removed.kept_rows,
            sessions_rows = state_rows,
            transactions = removed.transactions,
            longest_transaction_ms = removed.longest.as_millis() as u64,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "ck-mc: retire: deleted a retired agent's chat data for one session"
        );
        Ok(())
    }
}

/// Record, once per loaded session, which agent it belongs to: the agent
/// the route's scope names, with the session's role from its preset. The row
/// is written by the background writer, so Setup waits for nothing. A chat
/// whose row says it was deleted is never recorded again (the insert keeps
/// the existing row), whatever the Setup knows: with or without a folder,
/// whether or not its identity read answered. A session whose memory context
/// says Entorhinal reported its agent gone is not recorded either.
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
    pub stop: Box<dyn Fn(&SessionRef) -> Stopped + Send + Sync>,
}

impl Host for ModuleHost {
    fn write(&self, job: crate::search::background::ContextJob) -> bool {
        self.writer.run(job)
    }

    fn frozen(&self, session: &SessionRef) -> bool {
        // context.db rows are shared by every runner of a harness and id, so
        // a hold under any runner keeps them. A session already released to
        // another computer is no longer served here and its leftover rows go.
        match self
            .gate
            .check_moves_any_runner(&session.harness, &session.session)
        {
            Ok(()) => false,
            Err(gated) => gated.code != crate::agent_data::gate::SESSION_MOVED,
        }
    }

    fn hold(&self, session: &SessionRef, shared_rows: bool) {
        self.gate.hold_deleting(session, shared_rows);
    }

    fn release(&self, session: &SessionRef) {
        self.gate.release_deleting(session);
    }

    fn stop(&self, session: &SessionRef) -> Stopped {
        (self.stop)(session)
    }

    fn clear_sessions_db(&self, session: &SessionRef) -> Result<u64, String> {
        match &self.store {
            Some(store) => store.clear_session_counted(session),
            None => Ok(0),
        }
    }

    fn holders(&self, session: &str) -> Result<Vec<(String, String)>, String> {
        match &self.store {
            Some(store) => store.session_holders(session),
            None => Ok(Vec::new()),
        }
    }

    fn all_runners(&self) -> Result<SessionRunners, String> {
        match &self.store {
            Some(store) => store.all_session_runners(),
            None => Ok(SessionRunners::new()),
        }
    }
}
