//! Agent-data and local moves: move service, holds, quiesce, session drops and switch wrap-ups.

use super::*;

impl<C: RunnerClient + Router + Send + Sync + 'static> Module<C> {
    /// The move journal and its gate.
    pub fn journal(&self) -> &Arc<crate::agent_data::Journal> {
        &self.inner.journal
    }

    /// Whether this module serves moves: its manifest declares the
    /// `agent-data` service and its requests are served.
    pub fn agent_data_enabled(&self) -> bool {
        self.inner.agent_data.enabled()
    }

    /// One `agent-data` request from `caller`, the principal the daemon
    /// stamped on its route, answered with the reply's bytes or the
    /// contract's refusal.
    pub async fn agent_data(
        &self,
        caller: &str,
        body: &[u8],
    ) -> Result<Vec<u8>, cortexkit_role_agent_data::errors::ErrorBody> {
        self.inner.agent_data.handle(self, caller, body).await
    }

    /// The `mc-harness-switch/v1` service's work, by switch id.
    pub(crate) fn harness_switch(&self) -> &crate::harness_switch::Switch {
        &self.inner.harness_switch
    }

    /// Keep a worker from starting between the liveness check and the
    /// journal publishing the import hold. Switch claims use this same lock
    /// order: worker map before journal.
    pub(crate) fn with_import_workers<T>(
        &self,
        admit: impl FnOnce(&dyn Fn(&crate::agent_data::gate::import_holds::ImportClaim) -> bool) -> T,
    ) -> T {
        let workers = self.inner.workers.lock().expect("worker map");
        admit(&|claim| {
            workers.iter().any(|(key, slot)| {
                claim.names_id(&key.session)
                    && matches!(slot, Slot::Running(worker) if !worker.is_closed())
            })
        })
    }

    /// A switch may find a chat that was idle before this process saw a run end.
    /// Serialize its cleanup with the worker's sends and cadence updates.
    pub(crate) async fn retract_idle_sends(&self, key: &SessionRef) {
        let Some(store) = &self.inner.store else {
            return;
        };
        // A state that can't be read is left to the worker, which leaves it
        // alone too.
        if store
            .peek_state(key)
            .is_ok_and(|state| state.is_none_or(|state| !state.reminder_records.has_ride_sends()))
        {
            return;
        }
        let answer = {
            let mut workers = self.inner.workers.lock().expect("worker map");
            let Ok(slot) = self.worker_slot(&mut workers, key) else {
                return;
            };
            let Ok(worker) = self.running(slot, key) else {
                return;
            };
            let (reply, answer) = oneshot::channel();
            let _ = worker.send(Job::RetractIdleSends(reply));
            answer
        };
        // The switch should still proceed if the worker is busy. If the job
        // has not started yet it will see that nobody is waiting and skip it.
        let _ = tokio::time::timeout(Duration::from_secs(1), answer).await;
    }

    /// Hand the harness switch's `wrapup.start` to `key`'s worker, as a
    /// command run is handed over: a chat no worker holds gets one when its
    /// saved state exists. The receiver yields the worker's answer.
    pub(crate) fn switch_wrapup(
        &self,
        key: &SessionRef,
    ) -> oneshot::Receiver<crate::session::wrapup_switch::SwitchWrapupAnswer> {
        use crate::session::wrapup_switch::SwitchWrapupAnswer;
        let (reply, answer) = oneshot::channel();
        let mut workers = self.inner.workers.lock().expect("worker map");
        if !workers.contains_key(key)
            && self
                .inner
                .store
                .as_ref()
                .is_some_and(|store| store.may_have_state(key))
        {
            if let Err(gated) = self.worker_slot(&mut workers, key) {
                let _ = reply.send(SwitchWrapupAnswer::Gated(gated.refusal()));
                return answer;
            }
        }
        match workers.get_mut(key) {
            Some(slot) => {
                let worker = match self.running(slot, key) {
                    Ok(worker) => worker,
                    Err(gated) => {
                        let _ = reply.send(SwitchWrapupAnswer::Gated(gated.refusal()));
                        return answer;
                    }
                };
                if let Err(failed) = worker.send(Job::SwitchWrapup(reply)) {
                    if let Job::SwitchWrapup(reply) = failed.0 {
                        let _ = reply.send(SwitchWrapupAnswer::Unknown);
                    }
                }
            }
            None => {
                let _ = reply.send(SwitchWrapupAnswer::Unknown);
            }
        }
        answer
    }

    /// After a mover in this process wrote a chat's move records: learn them
    /// as a Setup learns them ([`Module::setup`]), and drop the old name's
    /// worker, app projection and Setup data, so nothing goes on serving a
    /// moved or half-moved chat under its old name. `moves` was read from
    /// the destination's fence on the caller's own connection.
    pub(crate) fn learn_local_moves(&self, moves: crate::agent_data::gate::SetupMoves) {
        let mut set_up = self.inner.set_up.lock().expect("setup sessions");
        for source in self.inner.journal.gate().learn_setup_moves(moves) {
            self.drop_session_locked(&mut set_up, &source, SessionDrop::LocalMove);
        }
    }

    /// Before a harness switch's mover starts on chats it already holds:
    /// wait until every worker of either name (harness and session id, any
    /// runner) is parked, then, at an instant when none is unparked, run
    /// `parked` (the caller turns its hold into the run hold that stops
    /// serving the chats) and discard every worker of either name, its
    /// in-memory session and Setup data, without a save. The wait is a park,
    /// as an agent-data freeze uses: a worker answers it only once it takes
    /// it off its queue, so the job before it has finished, its save
    /// included. The chats are still served while the move waits, so a
    /// worker can start meanwhile: after the parked workers report, the
    /// workers are collected again under the worker map lock, and newcomers
    /// are parked and waited for in the same `budget`. The parked workers
    /// are let go only after the discard is queued, so their next job is the
    /// discard. False when the budget ends first; then `parked` does not
    /// run, nothing is discarded and the parked workers go on.
    pub(crate) async fn quiesce_chats(
        &self,
        names: &[(String, String)],
        budget: Duration,
        parked: impl FnOnce(),
    ) -> bool {
        let named = |key: &SessionRef| {
            names
                .iter()
                .any(|(harness, session)| &key.harness == harness && &key.session == session)
        };
        let deadline = tokio::time::Instant::now() + budget;
        // The workers parked so far, by key, with the sender that names the
        // worker (a key's slot may be a newer worker than the one parked).
        let mut held: Vec<(SessionRef, mpsc::UnboundedSender<Job>, oneshot::Sender<()>)> =
            Vec::new();
        let mut parked = Some(parked);
        loop {
            // Checked here too: parks that answer at once must not keep the
            // loop going past the budget.
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            let mut reached = Vec::new();
            {
                let mut set_up = self.inner.set_up.lock().expect("setup sessions");
                let mut workers = self.inner.workers.lock().expect("worker map");
                let newcomers: Vec<(SessionRef, mpsc::UnboundedSender<Job>)> = workers
                    .iter()
                    .filter_map(|(key, slot)| match slot {
                        Slot::Running(jobs)
                            if named(key)
                                && !held.iter().any(|(_, parked, _)| parked.same_channel(jobs)) =>
                        {
                            Some((key.clone(), jobs.jobs.clone()))
                        }
                        _ => None,
                    })
                    .collect();
                if newcomers.is_empty() {
                    // Every worker of either name is parked (or quiet):
                    // take the run hold and discard them, all under the
                    // worker map lock, so no worker starts in between.
                    (parked.take().expect("runs once"))();
                    let keys: Vec<SessionRef> =
                        workers.keys().filter(|key| named(key)).cloned().collect();
                    for key in &keys {
                        self.drop_session_in(
                            &mut set_up,
                            &mut workers,
                            key,
                            SessionDrop::LocalMove,
                        );
                    }
                    drop(workers);
                    drop(set_up);
                    drop(held);
                    return true;
                }
                for (key, jobs) in newcomers {
                    let (at, here) = oneshot::channel();
                    let (release, until) = oneshot::channel();
                    // A worker that ended meanwhile drops its answer: it runs
                    // nothing.
                    if jobs.send(Job::Park { at, until }).is_ok() {
                        reached.push(here);
                    }
                    held.push((key, jobs, release));
                }
            }
            #[cfg(test)]
            {
                let pause = WHILE_QUIESCING
                    .lock()
                    .unwrap()
                    .as_mut()
                    .and_then(|hook| hook());
                if let Some(pause) = pause {
                    tokio::time::sleep(pause).await;
                }
            }
            let all = tokio::time::timeout_at(deadline, async {
                for here in reached {
                    let _ = here.await;
                }
            })
            .await;
            if all.is_err() {
                // Dropping `held` lets the parked workers go on.
                return false;
            }
        }
    }

    /// Run the jobs the session's worker held while a move held the
    /// session. Jobs stay held while the move still holds it; a session
    /// with no worker, or a quiet one, holds nothing.
    pub fn resume(&self, session: &SessionRef) {
        let _ = self.send_running(session, Job::Resume);
    }

    /// Finish, in the background, every install of a move the journal
    /// records as started ([`crate::agent_data::Service::recover`]). It
    /// runs at every start, whether or not this build serves moves.
    pub fn spawn_move_recovery(&self) {
        let module = self.clone();
        tokio::spawn(async move { module.inner.agent_data.recover(&module).await });
    }

    /// Drop what this process keeps for a session a move took over: its
    /// worker, which discards the jobs it held, its Setup, its cached
    /// project, and what the app reads hold for it (its projection, message
    /// index and captured request heads). For a session whose rows were
    /// `replaced` by an install, the cached project and the app reads'
    /// projection of the session under any runner go too: context and app
    /// reads match a session by harness and id, and both would otherwise
    /// answer from the rows the install replaced. A retired agent's session
    /// is dropped the same way before its rows are deleted.
    pub(super) fn drop_session(&self, session: &SessionRef, cut: &str, cause: Dropped) {
        let mut set_up = self.inner.set_up.lock().expect("setup sessions");
        let cause = match cause {
            Dropped::Replaced => SessionDrop::Replaced(cut),
            Dropped::Released => SessionDrop::Released(cut),
            Dropped::Retired => SessionDrop::Retired,
        };
        self.drop_session_locked(&mut set_up, session, cause);
    }

    pub(super) fn drop_session_locked(
        &self,
        set_up: &mut HashMap<SessionRef, SetUp>,
        session: &SessionRef,
        cause: SessionDrop<'_>,
    ) {
        let mut workers = self.inner.workers.lock().expect("worker map");
        self.drop_session_in(set_up, &mut workers, session, cause);
    }

    /// [`Module::drop_session_locked`] for a caller that already holds the
    /// worker map lock (taken after the Setup lock, as everywhere).
    fn drop_session_in(
        &self,
        set_up: &mut HashMap<SessionRef, SetUp>,
        workers: &mut HashMap<SessionRef, Slot>,
        session: &SessionRef,
        cause: SessionDrop<'_>,
    ) {
        // The app projection was built from the rows and views the move
        // took away or replaced. Do not let a later read reuse it.
        use crate::app_read::ForgetScope;
        let scope = match cause {
            SessionDrop::LocalMove => ForgetScope::MovedAway,
            SessionDrop::Replaced(_) => ForgetScope::SharedRows,
            _ => ForgetScope::Runner,
        };
        self.inner.app_read.forget_session(session, scope);
        Self::forget_setup(&self.inner, set_up, session, cause);
        let (cut, dropped) = match cause {
            SessionDrop::Released(cut) => (Some(cut), Some(Dropped::Released)),
            SessionDrop::Replaced(cut) => (Some(cut), Some(Dropped::Replaced)),
            SessionDrop::Retired => (None, Some(Dropped::Retired)),
            _ => (None, None),
        };
        let discard = |slot: &Slot| {
            // A quiet session has no worker: what it kept goes with its slot.
            if let Slot::Running(worker) = slot {
                let _ = worker.send(Job::Discard {
                    cut: cut.map(str::to_owned),
                    cause: dropped,
                });
            }
        };
        if matches!(cause, SessionDrop::LocalMove) {
            workers.retain(|key, slot| {
                let drop = cause.matches(key, session);
                if drop {
                    discard(slot);
                }
                !drop
            });
        } else if let Some(slot) = workers.remove(session) {
            discard(&slot);
        }
    }
}

/// The module as the `agent-data` service's host: its journal, its
/// sessions' workers and summarizer work, its `mc.db`, and the
/// daemon's catalog and Entorhinal through its client.
impl<C: RunnerClient + Router + Send + Sync + 'static> crate::agent_data::Host for Module<C> {
    fn journal(&self) -> &crate::agent_data::Journal {
        &self.inner.journal
    }

    fn historian_running(&self, session: &SessionRef) -> bool {
        self.inner.runs.running(session)
    }

    async fn probe(&self, session: &SessionRef, budget: Duration) -> crate::agent_data::Probe {
        use crate::agent_data::Probe;
        let (reply, answer) = oneshot::channel();
        match self.send_running(session, Job::Busy(reply)) {
            Err(ModuleError::UnknownSession) => return Probe::NoWorker,
            // A worker that stopped cannot say what it was doing.
            Err(_) => return Probe::NoAnswer,
            Ok(()) => {}
        }
        match tokio::time::timeout(budget, answer).await {
            Ok(Ok(view_unconfirmed)) => Probe::Answered { view_unconfirmed },
            Ok(Err(_)) | Err(_) => Probe::NoAnswer,
        }
    }

    fn context_db(&self) -> Option<std::path::PathBuf> {
        self.inner.db.as_ref().map(|db| db.path.clone())
    }

    fn sessions_version(&self) -> Option<u32> {
        self.inner
            .store
            .as_ref()
            .map(|store| store.found_schema_version)
    }

    async fn ready_participants(&self, capability: &str) -> Result<Vec<String>, String> {
        self.inner.client.ready_participants(capability).await
    }

    async fn entorhinal(
        &self,
        body: Vec<u8>,
    ) -> Option<Result<Vec<u8>, crate::client::EntorhinalRefusal>> {
        self.inner
            .client
            .entorhinal_call(&crate::agent_data::resolve::lookup_identity(), body)
            .await
    }

    async fn park(&self, session: &SessionRef, budget: Duration) -> crate::agent_data::Park {
        use crate::agent_data::{Park, Parked};
        let (at, reached) = oneshot::channel();
        let (release, until) = oneshot::channel();
        match self.send_running(session, Job::Park { at, until }) {
            Err(ModuleError::UnknownSession) => return Park::NoWorker,
            Err(_) => return Park::NoAnswer,
            Ok(()) => {}
        }
        match tokio::time::timeout(budget, reached).await {
            Ok(Ok(view_unconfirmed)) => Park::Parked(Parked {
                view_unconfirmed,
                release,
            }),
            Ok(Err(_)) | Err(_) => Park::NoAnswer,
        }
    }

    fn resume(&self, session: &SessionRef) {
        let _ = self.send_running(session, Job::Resume);
    }

    fn forget(&self, session: &SessionRef, cut: &str) {
        self.drop_session(session, cut, Dropped::Released);
    }

    fn reset(&self, session: &SessionRef, cut: &str) {
        self.drop_session(session, cut, Dropped::Replaced);
    }

    fn active(&self, session: &SessionRef) -> bool {
        // A quiet session still runs here: its next job starts its worker
        // again.
        self.inner
            .workers
            .lock()
            .expect("worker map")
            .contains_key(session)
    }

    fn state_rows(&self, session: &SessionRef) -> Result<Value, String> {
        match &self.inner.store {
            Some(store) => store.session_rows(session),
            None => Ok(Value::Object(Default::default())),
        }
    }

    fn clear_state(&self, session: &SessionRef) -> Result<(), String> {
        match &self.inner.store {
            Some(store) => store.clear_session(session),
            None => Ok(()),
        }
    }

    fn memory_owners(&self, session: &SessionRef) -> crate::moved_numbers::Owners {
        use crate::moved_numbers::{Owners, Workspace};
        let context = self
            .inner
            .store
            .as_ref()
            .and_then(|store| store.memory_context(session));
        match context {
            Some(context) if context.project_id.is_some() => Owners {
                project: context.project_id,
                workspace: Workspace::Known(context.workspace_id),
            },
            // Only a running Setup knows the workspace of a chat without a
            // project, and nothing is known of a chat without a context.
            _ => Owners::default(),
        }
    }

    fn wake_legacy_projects(&self) {
        self.inner.legacy_wake.installed_legacy_rows();
    }

    fn activated(&self, session: &SessionRef) {
        self.app_installed(session);
    }

    async fn door(
        &self,
        method: &str,
        params: Value,
        deadline: Duration,
    ) -> Result<Value, crate::client::DoorRefusal> {
        self.inner.client.door_call(method, params, deadline).await
    }

    fn stream(&self) -> String {
        self.inner.client.door_stream()
    }
}
