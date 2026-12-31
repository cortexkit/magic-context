//! Stretch work belonging to one active session worker. Foreground jobs only
//! mark work; selection and model calls run beside the worker, with a fresh
//! admission check before the model call.
//!
//! Writing a text is not session activity: once the session's quiet time has
//! passed ([`Worker::go_quiet`]) no new write starts, a write already in
//! flight is waited for and stored. Only managed chats pick up deferred
//! checks when they are active again ([`Worker::wake`]).

use super::*;
use crate::summary::stretch::write::{
    child,
    queue::{Admission, Lease, Permit},
    schedule::{self, Checked},
    store::{self, Saved},
};
use crate::summary::stretch::HistoryStretch;
use crate::summary::telemetry::Record;
use tokio::task::JoinSet;
use tokio::time::Instant;

/// How often a save that failed with a storage error is tried again, and
/// how long apart, before the result is given up and written again later.
const SAVE_RETRIES: u8 = 3;
const SAVE_RETRY_DELAY: Duration = Duration::from_secs(1);
/// The wait before the next check after a result could not be saved at all.
const SAVE_FAILED_RETRY: Duration = Duration::from_secs(5 * 60);

#[derive(Default)]
pub(super) struct Worker {
    phase: Phase,
    tasks: JoinSet<Event>,
    check_again: bool,
    /// One ordinary publication can pay for one personal stretch. Never
    /// store this permission: after a restart the app may have run the question.
    personal_permission: bool,
    /// The session's quiet time has passed: no new write starts.
    quiet: bool,
    /// A check was wanted while `quiet`; it is made when the session is
    /// active again, as a resumed session's first check is.
    deferred: bool,
    /// Writes in a row that never reached a model; their retry wait doubles
    /// with each one. Kept in memory only, so a new worker starts again at
    /// the first wait.
    undelivered: u32,
}

#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Blocked,
    Requested,
    Key(oneshot::Receiver<()>),
    Permit(oneshot::Receiver<Permit>),
    /// A short wait after a result that could not be saved.
    Timer(Instant),
    /// The next check is made when the clock reads this stored time.
    Until(schedule::Clock, i64),
    Running,
    /// A finished write whose save failed, tried again at the instant.
    Saving(Instant, Box<Completed>),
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
    record: Option<Record>,
    app: Option<AppWork>,
    /// Saves of this result that already failed with a storage error.
    failed_saves: u8,
}

/// A pending app conversation belongs to the result until it is stored. If
/// the worker is dropped or parked in the meantime, no one will read it again.
struct AppWork(Option<Box<dyn FnOnce(bool) + Send>>);

impl AppWork {
    fn new<C: RunnerClient + Send + Sync + 'static>(app: AppSummary<C>) -> Self {
        Self(Some(Box::new(move |stored_or_given_up| {
            tokio::spawn(async move {
                if stored_or_given_up {
                    app.finish_work().await;
                }
                // There is nothing to recover, even if a send or result read
                // failed after the app started work. Ending is idempotent.
                app.abandon_work().await;
            });
        })))
    }

    fn finish(mut self) {
        if let Some(close) = self.0.take() {
            close(true);
        }
    }
}

impl Drop for AppWork {
    fn drop(&mut self) {
        if let Some(close) = self.0.take() {
            close(false);
        }
    }
}

impl Worker {
    pub(super) fn published(&mut self) {
        if !self.quiet && !matches!(self.phase, Phase::Parked) {
            self.personal_permission = true;
            self.request();
        }
    }

    fn finish_app(&mut self, app: AppWork) {
        app.finish();
        if self.personal_permission {
            self.request();
        }
    }

    pub(super) fn request(&mut self) {
        match self.phase {
            Phase::Parked => {}
            _ if self.quiet => self.deferred = true,
            Phase::Idle | Phase::Blocked | Phase::Timer(_) | Phase::Until(..) => {
                self.phase = Phase::Requested
            }
            Phase::Running | Phase::Saving(..) | Phase::Handling => self.check_again = true,
            Phase::Requested | Phase::Key(_) | Phase::Permit(_) => {}
        }
    }

    /// A write is being prepared, written or saved. Only this keeps a
    /// session whose quiet time has passed from being freed.
    pub(super) fn in_flight(&self) -> bool {
        matches!(self.phase, Phase::Running | Phase::Saving(..))
    }

    /// The session's quiet time has passed. A pending check, a wait for the
    /// key or a permit and the retry timer are dropped: the retry is read
    /// from the store when the session is active again. A write in flight
    /// goes on and is stored, but starts no other.
    pub(super) fn go_quiet(&mut self) {
        self.quiet = true;
        let personal_pending = std::mem::take(&mut self.personal_permission);
        if !self.in_flight() && !matches!(self.phase, Phase::Idle | Phase::Parked) {
            self.phase = Phase::Idle;
            self.deferred = !personal_pending;
        }
    }

    pub(super) fn is_quiet(&self) -> bool {
        self.quiet
    }

    /// The session has a job again: make the check its quiet time held back.
    pub(super) fn wake(&mut self) {
        if std::mem::take(&mut self.quiet) && std::mem::take(&mut self.deferred) {
            self.request();
        }
    }

    /// Wait for the next check in `wait`, unless the session went quiet.
    fn retry_after(&mut self, wait: Phase) {
        if self.quiet {
            self.deferred = true;
        } else {
            self.phase = wait;
        }
    }

    /// The wait before retrying a write that never reached a model: five
    /// minutes, doubling with each such write in a row, up to an hour.
    fn undelivered_retry_ms(&self) -> i64 {
        let doubled = store::FIRST_UNDELIVERED_RETRY_MS << self.undelivered.min(4);
        doubled.min(store::MAX_UNDELIVERED_RETRY_MS)
    }

    pub(super) fn pause_for_move(&mut self) {
        if !matches!(self.phase, Phase::Idle | Phase::Parked) {
            // Stretch texts are not carried in a move. Drop the result and
            // leave managed runner children alone; app work cleans itself up.
            *self = Self {
                phase: Phase::Parked,
                ..Self::default()
            };
        }
    }

    pub(super) fn resume_from_move(&mut self, personal: bool) {
        if matches!(self.phase, Phase::Parked) {
            self.phase = if personal {
                Phase::Idle
            } else {
                Phase::Requested
            };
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
            Phase::Until(clock, at) => {
                clock.reach(*at).await;
                Event::Check(None)
            }
            Phase::Running => match self.tasks.join_next().await {
                Some(Ok(event)) => event,
                _ => Event::Abandoned,
            },
            Phase::Saving(at, _) => {
                tokio::time::sleep_until(*at).await;
                match std::mem::take(&mut self.phase) {
                    Phase::Saving(_, completed) => Event::Completed(completed),
                    _ => unreachable!("the phase is not changed while it is awaited"),
                }
            }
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
        // A result the model was paid for is stored even when the session
        // no longer writes texts; nothing else runs for such a session.
        if !matches!(&event, Event::Completed(_)) && !session.supports_stretch_writes() {
            self.personal_permission = false;
            return;
        }
        let personal = session.personal();
        // Past the quiet time only a write already in flight is finished.
        if self.quiet && matches!(&event, Event::Check(_) | Event::Prepared(_)) {
            self.deferred = !personal;
            return;
        }
        if personal
            && !self.personal_permission
            && matches!(&event, Event::Check(_) | Event::Prepared(_))
        {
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
                        if personal {
                            self.personal_permission = false;
                        } else if self.check_again {
                            self.request();
                        }
                    }
                    Ok(Checked::Wait(at)) => {
                        if personal {
                            self.personal_permission = false;
                        } else if self.check_again {
                            self.request();
                        } else {
                            self.retry_after(Phase::Until(inner.stretch_clock.clone(), at));
                        }
                    }
                    Err(_) => {
                        tracing::debug!(session = %owner.session, "ck-mc: history stretch check could not read its input");
                        if personal {
                            self.personal_permission = false;
                        } else if self.check_again {
                            self.request();
                        }
                    }
                    Ok(Checked::Due {
                        stretch,
                        input,
                        deletion_fence,
                    }) => {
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
                        let app = personal.then(|| summary_work::app(&client, &owner));
                        if personal {
                            self.personal_permission = false;
                        }
                        let stop_sessions = Arc::clone(&inner.stop_sessions);
                        let telemetry = inner
                            .search
                            .as_ref()
                            .map(|writer| writer.historian_writer());
                        let mut live = inner.stretch_live.clone();
                        self.phase = Phase::Running;
                        self.tasks.spawn(async move {
                            let app_work = app.as_ref().map(|app| AppWork::new(Arc::clone(app)));
                            let request = child::Request {
                                owner: &owner,
                                child_harness: options.harness.as_deref(),
                                project_root: options.project_root.as_deref(),
                                project: options.project.as_deref(),
                                payer: &options.payer,
                                agent_id: options.agent_id.as_deref(),
                                keep_subagents: options.keep_subagents,
                                stretch: &stretch,
                                input: &input,
                                deletion_fence: Some(&deletion_fence),
                            };
                            let child::FinishedWrite { outcome, record } = tokio::select! {
                                biased;
                                _ = live.changed() => return Event::Abandoned,
                                outcome = stop_sessions.track(
                                    &owner, crate::stop_session::Kind::SuperSummary, None,
                                    // Starting a task copies all of it, several times in a
                                    // debug build, so the write itself goes onto the heap.
                                    async {
                                        match &app {
                                            Some(app) => Box::pin(child::run(app.as_ref(), &db, &request, telemetry)).await,
                                            None => Box::pin(child::run(client.as_ref(), &db, &request, telemetry)).await,
                                        }
                                    },
                                ) => outcome,
                            };
                            Event::Completed(Box::new(Completed {
                                lease,
                                permit,
                                stretch,
                                outcome,
                                record,
                                app: app_work,
                                failed_saves: 0,
                            }))
                        });
                    }
                }
            }
            Event::Completed(completed) => {
                let rewrite = completed.stretch.rewrite_pending();
                let saved = store::save(
                    db,
                    &owner.harness,
                    &owner.session,
                    &completed.stretch,
                    &completed.outcome,
                    inner.stretch_clock.now(),
                    self.undelivered_retry_ms(),
                );
                let saved = match saved {
                    Ok(saved) => saved,
                    Err(_) if completed.failed_saves < SAVE_RETRIES => {
                        // A busy or briefly failing store: keep the paid
                        // result, with its key and permit, and try again.
                        let mut completed = completed;
                        completed.failed_saves += 1;
                        self.phase = Phase::Saving(Instant::now() + SAVE_RETRY_DELAY, completed);
                        return;
                    }
                    Err(error) => {
                        // The text is lost and written again later. Waiting
                        // keeps a store that keeps failing from costing a
                        // model call on every check.
                        tracing::error!(
                            session = %owner.session,
                            stretch_index = completed.stretch.stretch_index,
                            rewrite = rewrite.then_some(true),
                            %error,
                            "ck-mc: history stretch result could not be stored"
                        );
                        if let Some(app) = completed.app {
                            self.finish_app(app);
                        } else {
                            self.retry_after(Phase::Timer(Instant::now() + SAVE_FAILED_RETRY));
                        }
                        return;
                    }
                };
                if saved == Saved::Rewrite {
                    if let Some(record) = &completed.record {
                        record.stretch_rewrite_stored();
                    }
                    if let child::WriteOutcome::Written(text) = &completed.outcome {
                        tracing::info!(
                            session = %owner.session,
                            harness = %owner.harness,
                            stretch_index = completed.stretch.stretch_index,
                            model = %text.model,
                            rewrite = true,
                            "ck-mc: history stretch text rewritten"
                        );
                    }
                }
                let Completed {
                    lease,
                    permit,
                    outcome,
                    app,
                    ..
                } = *completed;
                // Release the session key and the module's write permit
                // before asking for the next check.
                drop((lease, permit));
                if let Some(app) = app {
                    self.finish_app(app);
                    return;
                }
                if outcome.undelivered() {
                    self.undelivered = self.undelivered.saturating_add(1);
                } else {
                    self.undelivered = 0;
                }
                // A saved result asks for the next stretch. A refused one
                // (the stretch was cut again or written meanwhile) asks for
                // nothing: a check asked for during the write still runs, and
                // later ones come from the usual triggers, never in a loop.
                if saved != Saved::Refused || self.check_again {
                    self.request();
                }
            }
            Event::Abandoned => {
                if self.personal_permission {
                    self.request();
                }
            }
        }
    }
}

#[cfg(test)]
impl Worker {
    /// The phase's name, for tests that drive [`Worker::handle`] directly.
    pub(super) fn phase_name(&self) -> &'static str {
        match self.phase {
            Phase::Idle => "idle",
            Phase::Blocked => "blocked",
            Phase::Requested => "requested",
            Phase::Key(_) => "key",
            Phase::Permit(_) => "permit",
            Phase::Timer(_) | Phase::Until(..) => "timer",
            Phase::Running => "running",
            Phase::Saving(..) => "saving",
            Phase::Handling => "handling",
            Phase::Parked => "parked",
        }
    }
}

#[cfg(test)]
impl Event {
    pub(super) fn prepared(
        lease: Lease,
        plan: schedule::Plan,
        result: Result<Checked, String>,
    ) -> Self {
        Self::Prepared(Box::new(Prepared {
            lease,
            permit: None,
            budget: plan.budget,
            revision: plan.summaries.revision(),
            model: plan.model,
            result,
        }))
    }

    pub(super) fn completed(
        lease: Lease,
        permit: Permit,
        stretch: HistoryStretch,
        outcome: child::WriteOutcome,
    ) -> Self {
        Self::Completed(Box::new(Completed {
            lease,
            permit,
            stretch: Box::new(stretch),
            outcome,
            record: None,
            app: None,
            failed_saves: 0,
        }))
    }
}
