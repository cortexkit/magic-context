//! Session-owned model work. The model reader owns cancellation even when
//! a stop request wakes it before its deadline, so the two cannot send twice.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cortexkit_role_compaction::read::SessionRef;
use cortexkit_role_tool_provider::stop_session::{outcomes, StopItem, StopSessionReply, MAX_ITEMS};
use tokio::sync::watch;
use tokio::time::{timeout_at, Instant};

const BUDGET: Duration = Duration::from_secs(5);
const STAGE_REST: Duration = Duration::from_secs(5 * 60);
const REMEMBERED: usize = 8;

#[derive(Clone, Copy)]
pub(crate) enum Kind {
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
pub(crate) enum Outcome {
    Stopped,
    Finished,
    Refused,
    Unconfirmed,
}

#[derive(Default)]
pub(crate) struct Sessions(Mutex<State>);

type Answer = watch::Receiver<Option<Arc<StopSessionReply>>>;

#[derive(Default)]
struct State {
    next: u64,
    active: BTreeMap<u64, Entry>,
    resting: HashMap<String, Rest>,
    replies: HashMap<SessionRef, VecDeque<(String, Answer)>>,
}

struct Entry {
    owner: SessionRef,
    kind: Kind,
    stage: Option<(String, Vec<i64>)>,
    run: Option<Arc<Run>>,
    stop: bool,
    between_runs: watch::Sender<Option<Outcome>>,
}

struct Rest {
    until: Instant,
    facts: Vec<i64>,
}

impl State {
    fn expire_rests(&mut self, now: Instant) {
        self.resting.retain(|_, rest| now < rest.until);
    }
}

tokio::task_local! {
    static WORK: Work;
}

struct Work {
    sessions: Arc<Sessions>,
    id: u64,
}

impl Drop for Work {
    fn drop(&mut self) {
        if let Some(entry) = self.sessions.0.lock().unwrap().active.remove(&self.id) {
            if entry.between_runs.borrow().is_none() {
                entry.between_runs.send_replace(Some(Outcome::Finished));
            }
        }
    }
}

impl Sessions {
    pub(crate) async fn track<T>(
        self: &Arc<Self>,
        owner: &SessionRef,
        kind: Kind,
        stage: Option<(String, Vec<i64>)>,
        work: impl Future<Output = T>,
    ) -> T {
        let id = {
            let mut state = self.0.lock().unwrap();
            let id = state.next;
            state.next += 1;
            state.active.insert(
                id,
                Entry {
                    owner: owner.clone(),
                    kind,
                    stage,
                    run: None,
                    stop: false,
                    between_runs: watch::channel(None).0,
                },
            );
            id
        };
        WORK.scope(
            Work {
                sessions: self.clone(),
                id,
            },
            work,
        )
        .await
    }

    pub(crate) fn stage_resting(&self, stage: &str) -> bool {
        let mut state = self.0.lock().unwrap();
        state.expire_rests(Instant::now());
        state.resting.contains_key(stage)
    }

    pub(crate) fn resting_facts(&self) -> HashSet<i64> {
        let mut state = self.0.lock().unwrap();
        state.expire_rests(Instant::now());
        state
            .resting
            .values()
            .flat_map(|rest| rest.facts.iter().copied())
            .collect()
    }

    pub(crate) async fn stop(
        &self,
        owner: SessionRef,
        request_id: String,
    ) -> Arc<StopSessionReply> {
        let mut answer = self.admit(owner, request_id);
        let reply = answer
            .wait_for(Option::is_some)
            .await
            .expect("stop answer retained")
            .clone()
            .unwrap();
        reply
    }

    fn admit(&self, owner: SessionRef, request_id: String) -> Answer {
        let mut state = self.0.lock().unwrap();
        let replies = state.replies.entry(owner.clone()).or_default();
        if let Some((_, answer)) = replies.iter().find(|(id, _)| id == &request_id) {
            return answer.clone();
        }
        let (publish, answer) = watch::channel(None);
        replies.push_back((request_id.clone(), answer.clone()));
        if replies.len() > REMEMBERED {
            replies.pop_front();
        }

        // Register each stop under the same lock that publishes run IDs. No
        // later run can join this snapshot, even while the reply is pending.
        let now = Instant::now();
        let deadline = now + BUDGET;
        state.expire_rests(now);
        let State {
            active, resting, ..
        } = &mut *state;
        let mut targets = Vec::new();
        for entry in active.values_mut().filter(|entry| entry.owner == owner) {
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
                entry.stop = true;
            }
            if let Some(run) = &entry.run {
                run.deadline.send_if_modified(|previous| {
                    if previous.is_none() {
                        *previous = Some(deadline);
                        true
                    } else {
                        false
                    }
                });
                targets.push((entry.kind, Some(run.clone()), run.outcome.subscribe()));
            } else if entry.stage.is_some() {
                targets.push((entry.kind, None, entry.between_runs.subscribe()));
            }
        }
        drop(state);
        // The first answer remains replayable even if that route closes
        // while the parallel model readers are still collecting their ACKs.
        tokio::spawn(async move {
            let mut counts = [0; 3];
            let mut results = Vec::with_capacity(targets.len());
            for (kind, run, mut answer) in targets {
                let outcome = timeout_at(deadline, answer.wait_for(Option::is_some))
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .and_then(|value| *value)
                    .unwrap_or(Outcome::Unconfirmed);
                counts[kind as usize] += 1;
                let id = run.and_then(|run| run.id.lock().unwrap().clone());
                results.push(kind.item(id, outcome));
            }
            tracing::info!(%request_id, summary = counts[0], memory_step = counts[1],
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
            publish.send_replace(Some(Arc::new(reply)));
        });
        answer
    }
}

struct Run {
    id: Mutex<Option<String>>,
    deadline: watch::Sender<Option<Instant>>,
    outcome: watch::Sender<Option<Outcome>>,
}

/// A send stays visible until its reader observes the end or completes
/// deadline cleanup. Only the live summary, stretch and stored-stage workers
/// install the scope; a lab can run the same code without exposing any work.
pub(crate) struct Reading {
    sessions: Arc<Sessions>,
    work_id: u64,
    run: Arc<Run>,
}

impl Reading {
    pub(crate) fn start() -> Result<Option<Self>, ()> {
        WORK.try_with(|work| {
            let mut state = work.sessions.0.lock().unwrap();
            let entry = state.active.get_mut(&work.id).expect("tracked worker");
            if entry.stop {
                entry.between_runs.send_replace(Some(Outcome::Stopped));
                return Err(());
            }
            let run = Arc::new(Run {
                id: Mutex::new(None),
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

    pub(crate) fn named(&self, id: &str) {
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

    pub(crate) fn deadline(&self) -> Option<Instant> {
        *self.run.deadline.borrow()
    }

    pub(crate) async fn requested(reading: Option<&Self>) {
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

    pub(crate) fn stop_work(&self) {
        if let Some(entry) = self
            .sessions
            .0
            .lock()
            .unwrap()
            .active
            .get_mut(&self.work_id)
        {
            entry.stop = true;
        }
    }

    pub(crate) fn completed(&self, outcome: Outcome) {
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

pub(crate) fn stopping() -> bool {
    WORK.try_with(|work| {
        let state = work.sessions.0.lock().unwrap();
        let entry = state.active.get(&work.id).expect("tracked worker");
        if entry.stop && entry.stage.is_some() && entry.between_runs.borrow().is_none() {
            entry.between_runs.send_replace(Some(Outcome::Stopped));
        }
        entry.stop
    })
    .unwrap_or(false)
}
