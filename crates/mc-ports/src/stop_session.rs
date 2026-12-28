//! Session-owned model work. The model reader owns cancellation even when
//! a stop request wakes it before its deadline, so the two cannot send twice.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use cortexkit_role_compaction::read::SessionRef;
use cortexkit_role_tool_provider::stop_session::{outcomes, StopItem, StopSessionReply, MAX_ITEMS};
use tokio::sync::watch;
use tokio::time::{timeout_at, Instant};

const BUDGET: Duration = Duration::from_secs(5);
const STAGE_REST: Duration = Duration::from_secs(5 * 60);
const REPLY_WINDOW: Duration = Duration::from_secs(10 * 60);
const REMEMBERED: usize = 256;

#[derive(Clone, Copy)]
pub enum Kind {
    Summary,
    MemoryStep,
    SuperSummary,
}

impl Kind {
    fn item(self, id: Option<String>, outcome: Outcome) -> StopItem {
        let (kind, label) = match self {
            Self::Summary => ("summary", "Summary of older messages"),
            Self::MemoryStep => ("memory_step", "Memory step"),
            Self::SuperSummary => ("super_summary", "Summary of summaries"),
        };
        let (name, reason) = match outcome {
            Outcome::Stopped => (outcomes::STOPPED, None),
            Outcome::Finished => (outcomes::ALREADY_FINISHED, None),
            Outcome::Refused => (outcomes::COULD_NOT_STOP, Some("Cancel was refused")),
            Outcome::Unconfirmed => (outcomes::COULD_NOT_STOP, Some("Cancel was not confirmed")),
        };
        let mut item = StopItem::new(kind, label, name);
        if let Some(id) = id {
            item = item.with_id(id);
        }
        if let Some(reason) = reason {
            item = item.with_reason(reason);
        }
        item
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Stopped,
    Finished,
    Refused,
    Unconfirmed,
}

impl Outcome {
    fn name(self) -> &'static str {
        match self {
            Self::Stopped => outcomes::STOPPED,
            Self::Finished => outcomes::ALREADY_FINISHED,
            Self::Refused | Self::Unconfirmed => outcomes::COULD_NOT_STOP,
        }
    }
}

#[derive(Default)]
pub struct Sessions(Mutex<State>);

type Answer = watch::Receiver<Option<Arc<StopSessionReply>>>;

#[derive(Default)]
struct State {
    next: u64,
    active: BTreeMap<u64, Entry>,
    resting: HashMap<String, Rest>,
    replies: HashMap<SessionRef, VecDeque<CachedAnswer>>,
    reaping_replies: bool,
    memory_jobs: HashMap<u64, HashSet<SessionRef>>,
    wrapup_stops: HashMap<SessionRef, u64>,
}

struct CachedAnswer {
    request_id: String,
    ticket: u64,
    answer: Answer,
    expires: Option<Instant>,
}

struct Entry {
    owner: SessionRef,
    kind: Kind,
    stage: Option<(String, Vec<i64>)>,
    run: Option<Arc<Run>>,
    stop: Option<Instant>,
    /// Set once the work ended its run under this lock ([`end_unless_stopped`]):
    /// a stop admitted later answers that this run had already finished.
    ended: Option<Arc<Run>>,
}

struct Rest {
    until: Instant,
    facts: Vec<i64>,
}

impl State {
    fn expire_rests(&mut self, now: Instant) {
        self.resting.retain(|_, rest| now < rest.until);
    }

    fn expire_replies(&mut self, now: Instant) -> Option<Instant> {
        let mut next = None;
        self.replies.retain(|_, replies| {
            replies.retain(|reply| match reply.expires {
                Some(at) if now >= at => false,
                Some(at) => {
                    next = Some(next.map_or(at, |next: Instant| next.min(at)));
                    true
                }
                None => true,
            });
            !replies.is_empty()
        });
        next
    }
}

tokio::task_local! {
    static WORK: Work;
}

pub struct Work {
    sessions: Arc<Sessions>,
    id: u64,
}

impl Work {
    pub async fn run<T>(self, work: impl Future<Output = T>) -> T {
        WORK.scope(self, work).await
    }
}

/// Keeps timer launches out between stop admission and the worker recording
/// the stop. If the stop's job is discarded before it runs, dropping it
/// clears the mark as well.
pub struct WrapupStop {
    sessions: Weak<Sessions>,
    owner: SessionRef,
    ticket: u64,
}

impl Drop for WrapupStop {
    fn drop(&mut self) {
        if let Some(sessions) = self.sessions.upgrade() {
            let mut state = sessions.0.lock().unwrap();
            if state.wrapup_stops.get(&self.owner) == Some(&self.ticket) {
                state.wrapup_stops.remove(&self.owner);
            }
        }
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        self.sessions.0.lock().unwrap().active.remove(&self.id);
    }
}

/// A memory filing job can recover stages for several chats. It skips work
/// for any chat stopped while the job was registered. The job itself is not
/// a stop item; only the work it has already started is.
pub struct MemoryJob {
    sessions: Arc<Sessions>,
    id: u64,
}

impl Drop for MemoryJob {
    fn drop(&mut self) {
        self.sessions.0.lock().unwrap().memory_jobs.remove(&self.id);
    }
}

impl MemoryJob {
    pub fn suppresses(&self, owner: &SessionRef) -> bool {
        self.sessions.0.lock().unwrap().memory_jobs[&self.id].contains(owner)
    }

    pub async fn track<T>(
        &self,
        owner: &SessionRef,
        stage: Option<(String, Vec<i64>)>,
        work: impl Future<Output = T>,
    ) -> Option<T> {
        let registration = self
            .sessions
            .register(owner, Kind::MemoryStep, stage, Some(self.id))?;
        Some(WORK.scope(registration, work).await)
    }
}

impl Sessions {
    pub async fn track<T>(
        self: &Arc<Self>,
        owner: &SessionRef,
        kind: Kind,
        stage: Option<(String, Vec<i64>)>,
        work: impl Future<Output = T>,
    ) -> T {
        let registration = self
            .register(owner, kind, stage, None)
            .expect("standalone work registers");
        WORK.scope(registration, work).await
    }

    fn register(
        self: &Arc<Self>,
        owner: &SessionRef,
        kind: Kind,
        stage: Option<(String, Vec<i64>)>,
        memory_job: Option<u64>,
    ) -> Option<Work> {
        let mut state = self.0.lock().unwrap();
        if memory_job.is_some_and(|job| state.memory_jobs[&job].contains(owner)) {
            return None;
        }
        Some(self.register_locked(&mut state, owner, kind, stage))
    }

    pub fn register_wrapup_retry(self: &Arc<Self>, owner: &SessionRef) -> Option<Work> {
        let mut state = self.0.lock().unwrap();
        if state.wrapup_stops.contains_key(owner) {
            return None;
        }
        Some(self.register_locked(&mut state, owner, Kind::Summary, None))
    }

    /// Run `end` unless a stop of `owner` has been admitted whose job the
    /// chat's session worker has not run yet (its [`WrapupStop`] is still
    /// held): then `end` is not run and `None` is returned. A stop's job is
    /// queued behind the worker's current one, so a Setup can meet a stop
    /// that found no work of the chat. The question and `end` run under the
    /// lock that admits stops, so such a stop is seen here or admitted after
    /// `end` returned. Stop admission waits for `end`, so it must be one short
    /// store write at most; a caller that writes the store takes the store's
    /// connection before calling this, as stage recovery reads the stops
    /// while holding that connection.
    pub fn unless_stop_pending<T>(&self, owner: &SessionRef, end: impl FnOnce() -> T) -> Option<T> {
        let state = self.0.lock().unwrap();
        if state.wrapup_stops.contains_key(owner) {
            return None;
        }
        let value = end();
        drop(state);
        Some(value)
    }

    fn register_locked(
        self: &Arc<Self>,
        state: &mut State,
        owner: &SessionRef,
        kind: Kind,
        stage: Option<(String, Vec<i64>)>,
    ) -> Work {
        let id = state.next;
        state.next += 1;
        state.active.insert(
            id,
            Entry {
                owner: owner.clone(),
                kind,
                stage,
                run: None,
                stop: None,
                ended: None,
            },
        );
        Work {
            sessions: self.clone(),
            id,
        }
    }

    pub fn memory_job(self: &Arc<Self>) -> MemoryJob {
        let mut state = self.0.lock().unwrap();
        let id = state.next;
        state.next += 1;
        state.memory_jobs.insert(id, HashSet::new());
        MemoryJob {
            sessions: self.clone(),
            id,
        }
    }

    pub fn stage_resting(&self, stage: &str) -> bool {
        let mut state = self.0.lock().unwrap();
        state.expire_rests(Instant::now());
        state.resting.contains_key(stage)
    }

    pub fn resting_facts(&self) -> HashSet<i64> {
        let mut state = self.0.lock().unwrap();
        state.expire_rests(Instant::now());
        state
            .resting
            .values()
            .flat_map(|rest| rest.facts.iter().copied())
            .collect()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn stop(
        self: &Arc<Self>,
        owner: SessionRef,
        request_id: String,
    ) -> Arc<StopSessionReply> {
        self.stop_with(owner, request_id, |_| None).await
    }

    pub async fn stop_with(
        self: &Arc<Self>,
        owner: SessionRef,
        request_id: String,
        on_admit: impl FnOnce(WrapupStop) -> Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> Arc<StopSessionReply> {
        let mut answer = self.admit(owner, request_id, on_admit);
        let reply = answer
            .wait_for(Option::is_some)
            .await
            .expect("stop answer retained")
            .clone()
            .unwrap();
        reply
    }

    fn admit(
        self: &Arc<Self>,
        owner: SessionRef,
        request_id: String,
        on_admit: impl FnOnce(WrapupStop) -> Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> Answer {
        let mut state = self.0.lock().unwrap();
        let now = Instant::now();
        state.expire_replies(now);
        let ticket = state.next;
        state.next += 1;
        let replies = state.replies.entry(owner.clone()).or_default();
        if let Some(reply) = replies.iter().find(|reply| reply.request_id == request_id) {
            return reply.answer.clone();
        }
        let (publish, answer) = watch::channel(None);
        replies.push_back(CachedAnswer {
            request_id: request_id.clone(),
            ticket,
            answer: answer.clone(),
            expires: None,
        });
        if replies.len() > REMEMBERED {
            replies.pop_front();
            tracing::warn!(target: "mc_module::stop_session", runner = %owner.runner, harness = %owner.harness, session = %owner.session,
                "ck-mc: session stop reply history reached its safety limit");
        }

        // Register each stop under the same lock that publishes run IDs. No
        // later run can join this snapshot, even while the reply is pending.
        let deadline = now + BUDGET;
        state.wrapup_stops.insert(owner.clone(), ticket);
        state.expire_rests(now);
        let State {
            active,
            resting,
            memory_jobs,
            ..
        } = &mut *state;
        for stopped_owners in memory_jobs.values_mut() {
            stopped_owners.insert(owner.clone());
        }
        let mut targets = Vec::new();
        for entry in active.values_mut().filter(|entry| entry.owner == owner) {
            if let Some(ended) = &entry.ended {
                // The work ended its run before this stop: nothing is left to
                // stop, and the reply says the run had already finished.
                targets.push((entry.kind, Some(ended.clone())));
                continue;
            }
            if let Some((stage, facts)) = &entry.stage {
                if resting.contains_key(stage) {
                    continue;
                }
                // A different job may already be scanning the same project.
                // Rest the stage and its facts before the cancellation releases them.
                resting.insert(
                    stage.clone(),
                    Rest {
                        until: now + STAGE_REST,
                        facts: facts.clone(),
                    },
                );
            }
            entry.stop.get_or_insert(now);
            if let Some(run) = &entry.run {
                run.deadline.send_if_modified(|previous| {
                    if previous.is_none() {
                        *previous = Some(deadline);
                        true
                    } else {
                        false
                    }
                });
                targets.push((entry.kind, Some(run.clone())));
            } else {
                targets.push((entry.kind, None));
            }
        }
        drop(state);
        let checkpoint = on_admit(WrapupStop {
            sessions: Arc::downgrade(self),
            owner: owner.clone(),
            ticket,
        });
        // The first answer remains replayable even if that route closes
        // while the parallel model readers are still collecting their ACKs.
        let sessions = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut counts = [0; 3];
            let mut results = Vec::with_capacity(targets.len());
            for (kind, run) in targets {
                let (id, outcome) = if let Some(run) = run {
                    let mut answer = run.outcome.subscribe();
                    let outcome = timeout_at(deadline, answer.wait_for(Option::is_some))
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .and_then(|value| *value)
                        .unwrap_or(Outcome::Unconfirmed);
                    let id = run.id.lock().unwrap().clone();
                    if matches!(outcome, Outcome::Refused | Outcome::Unconfirmed) {
                        let cancellation = if outcome == Outcome::Refused {
                            "refused"
                        } else {
                            "unconfirmed"
                        };
                        let submission = run.submission.lock().unwrap().clone();
                        tracing::warn!(target: "mc_module::stop_session", %request_id, runner = %owner.runner, harness = %owner.harness,
                            session = %owner.session, run_id = id.as_deref(), submission_id = submission.as_deref(),
                            outcome = outcome.name(), cancellation,
                            "ck-mc: session stop could not confirm cancellation");
                    }
                    (id, outcome)
                } else {
                    (None, Outcome::Stopped)
                };
                counts[kind as usize] += 1;
                results.push(kind.item(id, outcome));
            }
            if let Some(checkpoint) = checkpoint {
                let _ = timeout_at(deadline, checkpoint).await;
            }
            tracing::info!(target: "mc_module::stop_session", %request_id, summary = counts[0], memory_step = counts[1],
                super_summary = counts[2], outcomes = ?results.iter().map(|item| item.outcome.as_str()).collect::<Vec<_>>(),
                "ck-mc: session stop answered");
            let more = results.len().saturating_sub(MAX_ITEMS);
            results.truncate(MAX_ITEMS);
            let reply = StopSessionReply::new(results);
            let reply = if more == 0 {
                reply
            } else {
                reply.with_more(more as u64)
            };
            if let Some(sessions) = sessions.upgrade() {
                sessions.keep_reply(&owner, ticket);
            }
            publish.send_replace(Some(Arc::new(reply)));
        });
        answer
    }

    fn keep_reply(self: &Arc<Self>, owner: &SessionRef, ticket: u64) {
        let mut state = self.0.lock().unwrap();
        let Some(reply) = state
            .replies
            .get_mut(owner)
            .and_then(|replies| replies.iter_mut().find(|reply| reply.ticket == ticket))
        else {
            return;
        };
        let expires = Instant::now() + REPLY_WINDOW;
        reply.expires = Some(expires);
        // Every newly completed reply expires no earlier than the existing
        // ones. One timer can sleep until the next expiry without wakeups.
        if state.reaping_replies {
            return;
        }
        state.reaping_replies = true;
        let sessions = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut next = expires;
            loop {
                tokio::time::sleep_until(next).await;
                let Some(sessions) = sessions.upgrade() else {
                    break;
                };
                let mut state = sessions.0.lock().unwrap();
                let Some(at) = state.expire_replies(Instant::now()) else {
                    state.reaping_replies = false;
                    break;
                };
                next = at;
            }
        });
    }
}

struct Run {
    id: Mutex<Option<String>>,
    submission: Mutex<Option<String>>,
    deadline: watch::Sender<Option<Instant>>,
    outcome: watch::Sender<Option<Outcome>>,
}

/// A send stays visible until its reader observes the end or completes
/// deadline cleanup. Only the live summary, stretch and stored-stage workers
/// install the scope; a lab can run the same code without exposing any work.
pub struct Reading {
    sessions: Arc<Sessions>,
    work_id: u64,
    run: Arc<Run>,
}

impl Reading {
    // A stopped scope has no error details; callers already use the stop reply.
    #[allow(clippy::result_unit_err)]
    pub fn start() -> Result<Option<Self>, ()> {
        WORK.try_with(|work| {
            let mut state = work.sessions.0.lock().unwrap();
            let entry = state.active.get_mut(&work.id).expect("tracked worker");
            if entry.stop.is_some() {
                return Err(());
            }
            let run = Arc::new(Run {
                id: Mutex::new(None),
                submission: Mutex::new(None),
                deadline: watch::channel(None).0,
                outcome: watch::channel(None).0,
            });
            entry.run = Some(run.clone());
            Ok(Some(Reading {
                sessions: work.sessions.clone(),
                work_id: work.id,
                run,
            }))
        })
        .unwrap_or(Ok(None))
    }

    pub fn named(&self, id: &str) {
        let _state = self.sessions.0.lock().unwrap();
        // A send may take longer to name its run than we can hold a stop
        // request. Let an expired stop answer unconfirmed rather than act on
        // a run that might only have started after the window closed.
        if self
            .deadline()
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.run.deadline.send_replace(None);
        }
        *self.run.id.lock().unwrap() = Some(id.to_owned());
    }

    pub fn queued(&self, submission: &str) {
        *self.run.submission.lock().unwrap() = Some(submission.to_owned());
    }

    pub fn deadline(&self) -> Option<Instant> {
        *self.run.deadline.borrow()
    }

    pub async fn requested(reading: Option<&Self>) {
        if let Some(reading) = reading {
            let _ = reading
                .run
                .deadline
                .subscribe()
                .wait_for(Option::is_some)
                .await;
        } else {
            std::future::pending::<()>().await;
        }
    }

    pub fn completed(&self, outcome: Outcome) {
        self.run.outcome.send_replace(Some(outcome));
    }
}

impl Drop for Reading {
    fn drop(&mut self) {
        if let Some(entry) = self
            .sessions
            .0
            .lock()
            .unwrap()
            .active
            .get_mut(&self.work_id)
        {
            entry.run = None;
        }
        self.run.outcome.send_if_modified(|outcome| {
            if outcome.is_none() {
                *outcome = Some(Outcome::Unconfirmed);
                true
            } else {
                false
            }
        });
    }
}

pub fn stopping() -> bool {
    WORK.try_with(|work| {
        work.sessions.0.lock().unwrap().active[&work.id]
            .stop
            .is_some()
    })
    .unwrap_or(false)
}

/// End the current task's work with `end`, unless a stop of it has been
/// admitted: then `end` is not run and `None` is returned. The question and
/// `end` run under the lock that admits stops, so a stop is either admitted
/// before and `end` never runs, or admitted after `end` returned; that stop
/// finds the work ended and answers that the run `run_id` had already
/// finished, for as long as the work is tracked. Stop admission waits for
/// `end`, so it must be one short store write at most; a caller that writes
/// the store takes the store's connection before calling this, as stage
/// recovery reads the stops while holding that connection. Outside tracked
/// work no stop can come, and `end` simply runs.
pub fn end_unless_stopped<T>(run_id: &str, end: impl FnOnce() -> T) -> Option<T> {
    let mut end = Some(end);
    let tracked = WORK.try_with(|work| {
        let mut state = work.sessions.0.lock().unwrap();
        let entry = state.active.get_mut(&work.id).expect("tracked worker");
        if entry.stop.is_some() {
            return None;
        }
        let value = end.take().expect("ends once")();
        entry.ended = Some(Arc::new(Run {
            id: Mutex::new(Some(run_id.to_owned())),
            submission: Mutex::new(None),
            deadline: watch::channel(None).0,
            outcome: watch::channel(Some(Outcome::Finished)).0,
        }));
        Some(value)
    });
    match tracked {
        Ok(value) => value,
        Err(_) => Some(end.take().expect("ends once")()),
    }
}

/// Fresh preparation starts before there is a stage key. Once the store
/// reserves its facts, keep the same stop item and cover those facts if the
/// preparation was stopped while the reservation was being made.
pub fn prepared_stage(stage: String, facts: Vec<i64>) {
    let _ = WORK.try_with(|work| {
        let mut state = work.sessions.0.lock().unwrap();
        let entry = state.active.get_mut(&work.id).expect("tracked worker");
        let stopped_at = entry.stop;
        entry.stage = Some((stage.clone(), facts.clone()));
        if let Some(at) = stopped_at {
            state.resting.entry(stage).or_insert(Rest {
                until: at + STAGE_REST,
                facts,
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn stop_session_reaps_a_thousand_idle_chat_keys_without_another_request() {
        let sessions = Arc::new(Sessions::default());
        for id in 0..1000 {
            let owner = SessionRef::new("runner", "app", id.to_string());
            sessions.stop(owner, "request".into()).await;
        }
        assert_eq!(sessions.0.lock().unwrap().replies.len(), 1000);
        tokio::time::advance(Duration::from_secs(599)).await;
        assert_eq!(sessions.0.lock().unwrap().replies.len(), 1000);
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(sessions.0.lock().unwrap().replies.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn stop_session_safety_cap_evicts_only_the_oldest_request() {
        let sessions = Arc::new(Sessions::default());
        let owner = SessionRef::new("runner", "app", "chat");
        for id in 0..=256 {
            sessions.stop(owner.clone(), id.to_string()).await;
        }
        let state = sessions.0.lock().unwrap();
        let replies = &state.replies[&owner];
        assert_eq!(replies.len(), 256);
        assert_eq!(replies.front().unwrap().request_id, "1");
        assert_eq!(replies.back().unwrap().request_id, "256");
    }
}
