use super::{Inner, Job, Module, Session, Slot, QUIET_CARRY_TTL};
use crate::client::RunnerClient;
use crate::pass::Settings;
use crate::routing::Router;
use crate::session::{summary_route_retry::Wait, QuietCarry};
use crate::stop_session::Work;
use crate::summary::{account_wait::now_ms, run};
use cortexkit_role_compaction::read::SessionRef;
use std::ops::Deref;
use tokio::{sync::mpsc, time::Instant};

#[derive(Clone)]
pub(super) struct WorkerSlot {
    pub(super) jobs: mpsc::UnboundedSender<Job>,
    route_wait: Option<Wait>,
}

impl From<mpsc::UnboundedSender<Job>> for WorkerSlot {
    fn from(jobs: mpsc::UnboundedSender<Job>) -> Self {
        Self {
            jobs,
            route_wait: None,
        }
    }
}

impl Deref for WorkerSlot {
    type Target = mpsc::UnboundedSender<Job>;

    fn deref(&self) -> &Self::Target {
        &self.jobs
    }
}

pub(super) struct Hint {
    observed_at_ms: i64,
    wait: Wait,
}

impl<C: RunnerClient + Router + Send + Sync + 'static> Module<C> {
    /// Queue a fresh look only on sessions waiting for a route when the
    /// preference change arrived. The session worker checks the wait again.
    #[allow(dead_code)] // Called by the routing preference watch.
    pub(crate) fn retry_summary_routes(&self, observed_at_ms: i64) {
        let now = now_ms();
        let now_instant = Instant::now();
        let mut workers = self.inner.workers.lock().expect("worker map");
        for (key, slot) in workers.iter_mut() {
            let wait = match slot {
                Slot::Running(worker) => worker.route_wait,
                Slot::Quiet(quiet)
                    if now_instant.duration_since(quiet.idle_since) < QUIET_CARRY_TTL =>
                {
                    quiet.carry.summary_route_wait(now)
                }
                Slot::Quiet(_) => None,
            };
            if let Some(wait) = wait.filter(|wait| wait.matches_hint(observed_at_ms, now)) {
                if let Ok(worker) = self.running(slot, key) {
                    let _ = worker.send(Job::RetrySummaryRoutes(Hint {
                        observed_at_ms,
                        wait,
                    }));
                }
            }
        }
    }
}

fn current_wait(session: &Option<Session>, carry: &Option<QuietCarry>, now: i64) -> Option<Wait> {
    match (session, carry) {
        (Some(session), _) => session.summary_route_wait(now),
        (_, Some(carry)) => carry.summary_route_wait(now),
        _ => None,
    }
}

/// Refresh the dispatch hint only on a change and only in this worker's slot.
pub(super) fn mirror<C>(
    inner: &Inner<C>,
    key: &SessionRef,
    own: &mpsc::WeakUnboundedSender<Job>,
    session: &Option<Session>,
    carry: &Option<QuietCarry>,
    previous: &mut Option<Wait>,
) {
    let wait = current_wait(session, carry, now_ms());
    if *previous == wait {
        return;
    }
    *previous = wait;
    let mut workers = inner.workers.lock().expect("worker map");
    if let (Some(Slot::Running(worker)), Some(own)) = (workers.get_mut(key), own.upgrade()) {
        if worker.same_channel(&own) {
            worker.route_wait = wait;
        }
    }
}

impl Hint {
    /// Check the carry before hydrating it or reading summaries from the store.
    pub(super) fn can_dispatch<C>(
        &self,
        inner: &Inner<C>,
        key: &SessionRef,
        session: &Option<Session>,
        carry: &Option<QuietCarry>,
    ) -> bool {
        let now = now_ms();
        self.wait.matches_hint(self.observed_at_ms, now)
            && current_wait(session, carry, now) == Some(self.wait)
            && !inner.runs.running(key)
            && !inner.journal.gate().switch_runs(&key.harness, &key.session)
            && inner
                .stop_sessions
                .unless_stop_pending(key, || ())
                .is_some()
    }

    pub(super) fn prepare<C>(
        self,
        inner: &Inner<C>,
        key: &SessionRef,
        session: &mut Session,
        settings: &Settings,
    ) -> Option<Option<(run::Request, Work)>> {
        // A stop or move can arrive while a quiet session reloads. Register
        // before consuming the wait, as the normal wrap-up retry does.
        let gate = inner.journal.gate();
        if gate.check(key).is_err()
            || gate.switch_runs(&key.harness, &key.session)
            || inner.runs.running(key)
        {
            return None;
        }
        let work = inner.stop_sessions.register_wrapup_retry(key)?;
        let request =
            session.retry_summary_route(settings, self.wait, self.observed_at_ms, now_ms())?;
        Some(request.map(|request| (request, work)))
    }
}
