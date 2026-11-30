//! Deleting a retired agent's chat data.
//!
//! When an agent (an "Alfonso") is retired, Magic Context removes what it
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
pub(crate) mod rows;
pub(crate) mod scrub;
pub(crate) mod tables;
pub(crate) mod wire;

#[cfg(test)]
mod tests;

use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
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
    /// Whether an unfinished move holds the session (frozen, staged or being
    /// installed), or the move journal can't be read.
    fn frozen(&self, session: &SessionRef) -> bool;
    /// Drop what this process keeps in memory for the session.
    fn drop_loaded(&self, session: &SessionRef);
    /// Delete the session's rows in `sessions.db`; how many went.
    fn clear_sessions_db(&self, session: &SessionRef) -> Result<u64, String>;
    /// The runners `sessions.db` holds a session with this harness and id
    /// under.
    fn runners_of(&self, harness: &str, session: &str) -> Vec<String>;
    /// [`Self::runners_of`] for every session `sessions.db` holds, read at
    /// once.
    fn all_runners(&self) -> Result<SessionRunners, String>;
}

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

/// The check: one at a time, woken at start and by each change of the
/// agent-identity marker, with changes during a check folded into one more.
pub(crate) struct Retire<R, H> {
    pub(crate) registry: R,
    pub(crate) host: H,
    wake: Notify,
    /// A full check is due.
    full: AtomicBool,
    /// Agents whose repeat question is due.
    repeats: Mutex<BTreeSet<String>>,
    /// Agents with a repeat question scheduled.
    scheduled: Mutex<HashSet<String>>,
    /// Agents already warned about since start.
    warned: Mutex<HashSet<String>>,
    repeat_after: Duration,
    clock: Box<dyn Fn() -> i64 + Send + Sync>,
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
            scheduled: Mutex::default(),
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
        attribution::run(&self.registry, &self.host).await;
        self.bump();
        loop {
            self.wake.notified().await;
            self.step().await;
        }
    }

    /// The work one wake-up asks for: a full check when one is due, which
    /// also answers every due repeat question, else the due repeats.
    pub(crate) async fn step(self: &Arc<Self>) {
        let full = self.full.swap(false, Ordering::SeqCst);
        let repeats = std::mem::take(&mut *self.repeats.lock().expect("retire repeats"));
        if full {
            {
                let mut scheduled = self.scheduled.lock().expect("retire schedule");
                for agent in &repeats {
                    scheduled.remove(agent);
                }
            }
            self.check().await;
        } else {
            for agent in repeats {
                self.repeat(&agent).await;
            }
        }
    }

    /// Ask about every recorded agent once.
    pub(crate) async fn check(self: &Arc<Self>) {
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
        for (agent, gone_seen_at) in agents {
            let answer = self.registry.resolve(&agent).await;
            self.act(&agent, gone_seen_at, answer, false).await;
        }
    }

    /// The question a minute after the first `gone`/`deleted` answer.
    pub(crate) async fn repeat(self: &Arc<Self>, agent: &str) {
        self.scheduled
            .lock()
            .expect("retire schedule")
            .remove(agent);
        let owned = agent.to_owned();
        let gone_seen_at = match on_writer(&self.host, move |conn| {
            rows::gone_seen_at(conn, &owned).map_err(|error| error.to_string())
        })
        .await
        {
            Ok(Some(at)) => at,
            // Cleared meanwhile, or the store can't be read: the next check
            // decides.
            Ok(None) | Err(_) => return,
        };
        let answer = self.registry.resolve(agent).await;
        self.act(agent, Some(gone_seen_at), answer, true).await;
    }

    async fn act(
        self: &Arc<Self>,
        agent: &str,
        gone_seen_at: Option<i64>,
        answer: Resolution,
        repeat: bool,
    ) {
        let owned = agent.to_owned();
        match answer {
            Resolution::Live => {
                if gone_seen_at.is_some() {
                    tracing::info!(agent = %agent, "ck-mc: retire: an agent reported retired answers live again; nothing is deleted");
                    let _ = on_writer(&self.host, move |conn| {
                        rows::clear_gone(conn, &owned).map_err(|e| e.to_string())
                    })
                    .await;
                }
            }
            Resolution::Merged(into) => {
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
            }
            Resolution::Unknown => {
                // A repeat that no longer sees the agent retired starts over.
                if repeat {
                    let _ = on_writer(&self.host, move |conn| {
                        rows::clear_gone(conn, &owned).map_err(|e| e.to_string())
                    })
                    .await;
                }
                if self
                    .warned
                    .lock()
                    .expect("retire warnings")
                    .insert(agent.to_owned())
                {
                    tracing::warn!(agent = %agent, "ck-mc: retire: Entorhinal here does not know an agent the module recorded; nothing is deleted for it");
                }
            }
            Resolution::Failed(reason) => {
                if self
                    .warned
                    .lock()
                    .expect("retire warnings")
                    .insert(agent.to_owned())
                {
                    tracing::warn!(agent = %agent, %reason, "ck-mc: retire: Entorhinal gave no usable answer about an agent; nothing is deleted for it");
                }
            }
            Resolution::Deleted => {
                let now = (self.clock)();
                let repeat_ms = self.repeat_after.as_millis() as i64;
                match gone_seen_at {
                    None => {
                        let marked = on_writer(&self.host, move |conn| {
                            rows::mark_gone(conn, &owned, now).map_err(|e| e.to_string())
                        })
                        .await;
                        if marked.is_ok() {
                            tracing::info!(agent = %agent, "ck-mc: retire: Entorhinal reports an agent retired; asking again in a minute before deleting its chats");
                            self.schedule(agent, self.repeat_after);
                        }
                    }
                    Some(at) if repeat || now - at >= repeat_ms => {
                        self.delete_agent(agent).await;
                    }
                    Some(at) => {
                        let left = Duration::from_millis((repeat_ms - (now - at)).max(0) as u64);
                        self.schedule(agent, left);
                    }
                }
            }
        }
    }

    /// Ask about `agent` again after `delay`, once.
    fn schedule(self: &Arc<Self>, agent: &str, delay: Duration) {
        if !self
            .scheduled
            .lock()
            .expect("retire schedule")
            .insert(agent.to_owned())
        {
            return;
        }
        let this = Arc::clone(self);
        let agent = agent.to_owned();
        // The deadline counts from now, not from when the task first runs.
        let deadline = tokio::time::Instant::now() + delay;
        tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            this.repeats.lock().expect("retire repeats").insert(agent);
            this.wake.notify_one();
        });
    }

    /// Delete every session recorded for `agent`, which Entorhinal answered
    /// retired twice. A session a move holds is left for a later check.
    pub(crate) async fn delete_agent(self: &Arc<Self>, agent: &str) {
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
            if self.host.frozen(&session) {
                tracing::info!(agent = %agent, runner = %session.runner, harness = %session.harness, session = %session.session, "ck-mc: retire: a move holds a retired agent's session; it is deleted at a later check");
                continue;
            }
            if let Err(error) = self.delete_session(agent, &session).await {
                tracing::warn!(agent = %agent, runner = %session.runner, harness = %session.harness, session = %session.session, %error, "ck-mc: retire: deleting a retired agent's session failed; it is tried again at the next check");
            }
        }
    }

    async fn delete_session(
        self: &Arc<Self>,
        agent: &str,
        session: &SessionRef,
    ) -> Result<(), String> {
        let started = Instant::now();
        self.host.drop_loaded(session);
        // context.db keys a session's rows by harness and id alone. When
        // another runner's session holds the same harness and id here, those
        // rows are its too, so only this session's own state goes.
        let shared = self
            .host
            .runners_of(&session.harness, &session.session)
            .iter()
            .any(|runner| *runner != session.runner)
            || {
                let (agent, key) = (agent.to_owned(), session.clone());
                on_writer(&self.host, move |conn| {
                    conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM session_agent WHERE harness = ?1 AND session = ?2
                            AND (runner <> ?3 OR agent_id <> ?4))",
                        rusqlite::params![key.harness, key.session, key.runner, agent],
                        |row| row.get::<_, bool>(0),
                    )
                    .map_err(|e| e.to_string())
                })
                .await?
            };
        let removed = if shared {
            tracing::info!(agent = %agent, runner = %session.runner, harness = %session.harness, session = %session.session, "ck-mc: retire: another runner's session shares a retired session's id; its shared rows are kept");
            delete::Removed::default()
        } else {
            let key = session.clone();
            on_writer(&self.host, move |conn| {
                delete::delete_session(conn, &key.harness, &key.session)
            })
            .await?
        };
        let state_rows = self.host.clear_sessions_db(session)?;
        let (agent_owned, key) = (agent.to_owned(), session.clone());
        on_writer(&self.host, move |conn| {
            rows::remove(conn, &key, &agent_owned).map_err(|e| e.to_string())
        })
        .await?;
        tracing::info!(
            agent = %agent,
            runner = %session.runner,
            harness = %session.harness,
            session = %session.session,
            context_rows = removed.rows,
            excerpts_cleared = removed.excerpts,
            shared_tables_kept = removed.shared_skipped,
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
/// is written by the background writer, so Setup waits for nothing.
/// A session whose memory context says Entorhinal reported its agent gone
/// is not recorded: its rows were deleted with the agent, and recording it
/// again would delete it again at every check.
pub(crate) fn record_setup(
    writer: Option<&ContextWriter>,
    route: &crate::route::Route,
    session: &mut crate::session::Session,
) {
    if !session.take_agent_record() {
        return;
    }
    let Some(agent) = route.agent_id.as_deref().filter(|agent| !agent.is_empty()) else {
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
    pub drop: Box<dyn Fn(&SessionRef) + Send + Sync>,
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
            .check_any_runner(&session.harness, &session.session)
        {
            Ok(()) => false,
            Err(gated) => gated.code != crate::agent_data::gate::SESSION_MOVED,
        }
    }

    fn drop_loaded(&self, session: &SessionRef) {
        (self.drop)(session);
    }

    fn clear_sessions_db(&self, session: &SessionRef) -> Result<u64, String> {
        match &self.store {
            Some(store) => store.clear_session_counted(session),
            None => Ok(0),
        }
    }

    fn runners_of(&self, harness: &str, session: &str) -> Vec<String> {
        match &self.store {
            Some(store) => store.session_runners(harness, session),
            None => Vec::new(),
        }
    }

    fn all_runners(&self) -> Result<SessionRunners, String> {
        match &self.store {
            Some(store) => store.all_session_runners(),
            None => Ok(SessionRunners::new()),
        }
    }
}
