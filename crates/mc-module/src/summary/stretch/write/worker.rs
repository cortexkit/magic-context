//! Stretch work belonging to one active session worker. Foreground jobs only
//! mark work; selection and model calls run beside the worker, with a fresh
//! admission check before the model call.

use super::*;
use crate::summary::stretch::write::{
    child,
    queue::{Admission, Lease, Permit},
    schedule::{self, Checked},
    store,
};
use crate::summary::stretch::HistoryStretch;
use tokio::task::JoinSet;
use tokio::time::Instant;

#[derive(Default)]
pub(super) struct Worker {
    phase: Phase,
    tasks: JoinSet<Event>,
    check_again: bool,
}

#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Blocked,
    Requested,
    Key(oneshot::Receiver<()>),
    Permit(oneshot::Receiver<Permit>),
    Timer(Instant),
    Running,
    Handling,
    Parked,
}

pub(super) enum Event {
    Check(Option<Permit>),
    Prepared(Box<Prepared>),
    Completed(Box<Completed>),
    Abandoned,
}

pub(super) struct Prepared {
    lease: Lease,
    permit: Option<Permit>,
    model: String,
    budget: u64,
    revision: u64,
    result: Result<Checked, String>,
}

pub(super) struct Completed {
    lease: Lease,
    permit: Permit,
    stretch: Box<HistoryStretch>,
    outcome: child::WriteOutcome,
}

impl Worker {
    pub(super) fn request(&mut self) {
        match self.phase {
            Phase::Idle | Phase::Blocked | Phase::Timer(_) => self.phase = Phase::Requested,
            Phase::Running | Phase::Handling => self.check_again = true,
            Phase::Requested | Phase::Key(_) | Phase::Permit(_) | Phase::Parked => {}
        }
    }

    pub(super) fn pause_for_move(&mut self) {
        if !matches!(self.phase, Phase::Idle | Phase::Parked) {
            // Stretch texts are not carried in an agent move. Abandon the
            // child without touching the runner or committing its result.
            *self = Self {
                phase: Phase::Parked,
                ..Self::default()
            };
        }
    }

    pub(super) fn resume_from_move(&mut self) {
        if matches!(self.phase, Phase::Parked) {
            self.phase = Phase::Requested;
        }
    }

    /// Reconsider a check that was held for ordinary work or pressure,
    /// without creating work for a session that had no pending check.
    pub(super) fn ordinary_changed(&mut self) {
        if matches!(self.phase, Phase::Blocked) {
            self.request();
        }
    }

    pub(super) async fn next(&mut self) -> Event {
        let event = match &mut self.phase {
            Phase::Requested => Event::Check(None),
            Phase::Key(wait) => match wait.await {
                Ok(()) => Event::Check(None),
                Err(_) => Event::Abandoned,
            },
            Phase::Permit(wait) => match wait.await {
                Ok(permit) => Event::Check(Some(permit)),
                Err(_) => Event::Abandoned,
            },
            Phase::Timer(at) => {
                tokio::time::sleep_until(*at).await;
                Event::Check(None)
            }
            Phase::Running => match self.tasks.join_next().await {
                Some(Ok(event)) => event,
                _ => Event::Abandoned,
            },
            Phase::Idle | Phase::Blocked | Phase::Handling | Phase::Parked => {
                std::future::pending().await
            }
        };
        self.phase = Phase::Handling;
        event
    }

    pub(super) fn handle<C: RunnerClient + Router + Send + Sync + 'static>(
        &mut self,
        inner: &Arc<Inner<C>>,
        session: &mut Session,
        settings: &Settings,
        event: Event,
    ) {
        self.phase = Phase::Idle;
        if inner.stretch_live.has_changed().is_err() {
            return;
        }
        let Some(db) = inner.db.as_ref() else { return };
        if !matches!(&event, Event::Completed(_)) && !session.supports_stretch_writes() {
            return;
        }
        let owner = session.key();
        let admitted = |session: &mut Session| {
            !inner.runs.running(session.key()) && session.stretch_write_admitted(settings)
        };
        match event {
            Event::Check(permit) => {
                self.check_again = false;
                if !admitted(session) {
                    self.phase = Phase::Blocked;
                    return;
                }
                let owner = session.key().clone();
                let lease = match inner.stretch_queue.key(&owner) {
                    Admission::Ready(lease) => lease,
                    Admission::Wait(wait) => {
                        self.phase = Phase::Key(wait);
                        return;
                    }
                };
                let plan = session.stretch_plan(settings);
                let db = Arc::clone(db);
                let now = inner.stretch_clock.now();
                self.phase = Phase::Running;
                self.tasks.spawn_blocking(move || {
                    let result = schedule::check(&db, &owner, &plan, now);
                    Event::Prepared(Box::new(Prepared {
                        lease,
                        permit,
                        model: plan.model,
                        budget: plan.budget,
                        revision: plan.summaries.revision(),
                        result,
                    }))
                });
            }
            Event::Prepared(prepared) => {
                let Prepared {
                    lease,
                    permit,
                    model,
                    budget,
                    revision,
                    result,
                } = *prepared;
                if !admitted(session) {
                    self.phase = Phase::Blocked;
                    return;
                }
                let owner = session.key().clone();
                let plan = session.stretch_plan(settings);
                if (model, budget, revision) != (plan.model, plan.budget, plan.summaries.revision())
                {
                    self.request();
                    return;
                }
                match result {
                    Ok(Checked::Empty) => {
                        if self.check_again {
                            self.request();
                        }
                    }
                    Ok(Checked::Wait(at)) => {
                        if self.check_again {
                            self.request();
                        } else {
                            self.phase = Phase::Timer(inner.stretch_clock.deadline(at));
                        }
                    }
                    Err(_) => {
                        tracing::debug!(session = %owner.session, "ck-mc: history stretch check could not read its input");
                        if self.check_again {
                            self.request();
                        }
                    }
                    Ok(Checked::Due { stretch, input }) => {
                        let permit = match permit
                            .map_or_else(|| inner.stretch_queue.permit(), Admission::Ready)
                        {
                            Admission::Ready(permit) => permit,
                            Admission::Wait(wait) => {
                                self.phase = Phase::Permit(wait);
                                return;
                            }
                        };
                        let options = session.stretch_child_options(settings);
                        let db = Arc::clone(db);
                        let client = Arc::clone(&inner.client);
                        let telemetry = inner
                            .search
                            .as_ref()
                            .map(|writer| writer.historian_writer());
                        let mut live = inner.stretch_live.clone();
                        self.phase = Phase::Running;
                        self.tasks.spawn(async move {
                            let request = child::Request {
                                owner: &owner,
                                child_harness: options.harness.as_deref(),
                                project_root: options.project_root.as_deref(),
                                project: options.project.as_deref(),
                                agent_id: options.agent_id.as_deref(),
                                keep_subagents: options.keep_subagents,
                                stretch: &stretch,
                                input: &input,
                            };
                            let outcome = tokio::select! {
                                biased;
                                _ = live.changed() => return Event::Abandoned,
                                outcome = child::run(client.as_ref(), &db, &request, telemetry) => outcome,
                            };
                            Event::Completed(Box::new(Completed { lease, permit, stretch, outcome }))
                        });
                    }
                }
            }
            Event::Completed(completed) => {
                let Completed {
                    lease,
                    permit,
                    stretch,
                    outcome,
                } = *completed;
                let saved = store::commit(
                    db,
                    &owner.harness,
                    &owner.session,
                    &stretch,
                    &outcome,
                    inner.stretch_clock.now(),
                );
                drop(lease);
                drop(permit);
                match saved {
                    Ok(_) => self.request(),
                    // Do not resend in a loop if the store cannot record a result.
                    Err(_) => {
                        tracing::debug!(session = %owner.session, "ck-mc: history stretch result could not be stored")
                    }
                }
            }
            Event::Abandoned => {}
        }
    }
}
