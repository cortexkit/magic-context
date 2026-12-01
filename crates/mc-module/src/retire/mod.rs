//! Deleting a retired agent's chat data.
//!
//! When an agent is retired, Magic Context removes what it stores of that
//! agent's chats on this computer, whole: every row the list in [`tables`]
//! covers in `context.db`, and the chat's state in `sessions.db`. Project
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
pub(crate) mod delete;
pub(crate) mod fence;
pub(crate) mod rescore;
pub(crate) mod rows;
pub(crate) mod scrub;
pub(crate) mod tables;

#[cfg(test)]
pub(crate) mod tests;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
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

/// Whether `agent` is a usable agent id: not empty and not only blanks. An
/// unusable id is never recorded or deleted for.
pub(crate) fn usable_agent(agent: &str) -> bool {
    !agent.trim().is_empty()
}

/// The retire's work, one round at a time: woken at start and by each
/// change of the agent-identity marker, with changes during a round folded
/// into one more.
pub(crate) struct Retire<H> {
    pub(crate) host: H,
    wake: Notify,
    /// A round is due.
    full: AtomicBool,
    /// An Engram discard got an answer this build does not know since start.
    discard_warned: AtomicBool,
}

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

impl<H: Host> Retire<H> {
    pub(crate) fn new(host: H) -> Arc<Self> {
        Arc::new(Self {
            host,
            wake: Notify::new(),
            full: AtomicBool::new(false),
            discard_warned: AtomicBool::new(false),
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
    /// while a round runs causes exactly one more.
    pub(crate) fn bump(&self) {
        self.full.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }

    /// A round at start, then a round after each change of the marker, for
    /// as long as the module runs.
    pub(crate) async fn run(self: Arc<Self>) {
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

    /// One round: finish the deletes a restart or an error cut off, then ask
    /// Engram for the discards still due.
    pub(crate) async fn check(self: &Arc<Self>) {
        self.resume().await;
        self.discard_pending().await;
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

    /// Delete chat id `session` of retired agent `agent`, which the caller
    /// decided is to be deleted: hold it, drain its running work, check that
    /// both stores are ones this build fully knows, mark it `deleting` in one
    /// store transaction, then delete it whole. A chat a move holds is left
    /// for a later round; a store this build does not fully know leaves it
    /// stored, untouched.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn delete_chat(
        self: &Arc<Self>,
        agent: &str,
        session: &str,
    ) -> Result<Done, String> {
        let decided = {
            let session = session.to_owned();
            on_writer(&self.host, move |conn| {
                rows::decided(conn, &session).map_err(|e| e.to_string())
            })
            .await?
        };
        if let Some((state, _)) = decided {
            if state == "deleting" {
                self.finish(agent, session).await?;
                return Ok(Done::Deleted);
            }
            if state == "deleted" {
                return Ok(Done::Deleted);
            }
        }
        // 1. Hold the chat id: from here no Setup, notice or move starts for
        // it under any runner or harness. A move's prepare working on it
        // keeps it; it is tried again at a later round.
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
        // 3. Mark it `deleting` in one transaction, unless a store is not
        // one this build fully knows.
        let decision = {
            let (session, agent) = (session.to_owned(), agent.to_owned());
            let now = now_ms();
            on_writer(&self.host, move |conn| {
                let tx = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| e.to_string())?;
                let unknown: Vec<String> = decide::unknown_tables(&tx)
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .map(|table| format!("context.{table}"))
                    .chain(
                        sessions_unknown
                            .iter()
                            .map(|table| format!("sessions.{table}")),
                    )
                    .collect();
                let done = if unknown.is_empty() {
                    rows::begin_delete(&tx, &session, &agent, now).map_err(|e| e.to_string())?;
                    // Engram is asked to discard this module's stream in
                    // every session the chat was held in, once it is deleted
                    // ([`Retire::discard_pending`]).
                    let refs: std::collections::BTreeSet<String> = holders
                        .iter()
                        .map(|(runner, harness)| engram_ref(runner, harness, &session))
                        .chain(
                            rows::stamps(&tx, &session)
                                .map_err(|e| e.to_string())?
                                .into_iter()
                                .map(|(runner, harness, _)| engram_ref(&runner, &harness, &session)),
                        )
                        .collect();
                    let refs: Vec<String> = refs.into_iter().collect();
                    rows::record_discards(&tx, &session, &refs).map_err(|e| e.to_string())?;
                    Done::Deleted
                } else {
                    rows::leave_stored(&tx, &session, &agent, decide::UNKNOWN_TABLE, now)
                        .map_err(|e| e.to_string())?;
                    Done::LeftStored(decide::UNKNOWN_TABLE)
                };
                tx.commit().map_err(|e| e.to_string())?;
                Ok((done, unknown))
            })
            .await
        };
        let (done, unknown) = match decision {
            Ok(decided) => decided,
            Err(error) => {
                self.host.release(session);
                return Err(error);
            }
        };
        match done {
            Done::Deleted => {
                self.host.hold(session, Retired::Deleting);
                self.finish(agent, session).await?;
            }
            _ => {
                self.host.release(session);
                tracing::info!(agent = %agent, session = %session, unknown_tables = %unknown.join(","), "ck-mc: retire: a retired agent's chat was left stored, whole: a store holds tables this build does not know");
            }
        }
        Ok(done)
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
