//! Setup, notices and rides from the runner, their statement epochs, and the `pre_user` hook.

use super::*;

use cortexkit_role_compaction::notice::NoticeAnswer;
use cortexkit_role_compaction::ride::RideAnswer;
use cortexkit_role_compaction::setup::SetupAnswer;

impl<C: RunnerClient + Router + Send + Sync + 'static> Module<C> {
    /// `compaction.setup` for the session `route` is bound to. Answers at
    /// once; the session reads its transcript afterwards, on its worker.
    pub fn setup(&self, route: Route, request: SetupRequest) -> Result<SetupAnswer, ModuleError> {
        use crate::agent_data::gate::SetupMoves;

        let gate = self.inner.journal.gate();
        gate.check_journal(&route.session)
            .map_err(ModuleError::Gated)?;
        // The worker reads the move fence too late to refuse Setup. Read
        // the fence before taking the Setup lock or creating any live state.
        let local = self.inner.db.as_ref().and_then(|db| {
            match db.with_connection(|conn| SetupMoves::read(conn, &route.session)) {
                Ok(moves) => Some(moves),
                Err(error) => {
                    tracing::warn!(
                        session = %route.session.session,
                        %error,
                        "ck-mc: session: could not read its local move fence at Setup"
                    );
                    None
                }
            }
        });
        // Record the epoch and queue Setup under the lock that checks and
        // queues runner notices and `compaction.ride` requests for a view.
        // The same lock protects forgetting Setup data when a session is
        // dropped or moved away, or its idle transcript and view expire.
        // Register the new project and folder under that lock too.
        #[cfg(test)]
        if let Some(attempted) = SETUP_LOCK_ATTEMPT.take() {
            // Confirm contention at the lock itself, not just at thread start.
            assert!(matches!(
                self.inner.set_up.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
            let _ = attempted.send(());
        }
        let mut set_up = self.inner.set_up.lock().expect("setup sessions");
        if let Some(local) = local {
            for source in gate.learn_setup_moves(local) {
                self.drop_session_locked(&mut set_up, &source, SessionDrop::LocalMove);
            }
        }
        self.admit(&route.session)?;
        let features = preset::features(&request.preset)
            .ok_or_else(|| ModuleError::UnknownPreset(request.preset.clone()))?;
        let preset = crate::catalog::Preset::parse(&request.preset).expect("validated preset");
        self.inner.client.runner_setup(&route.session.runner);
        if let Some(project) = &route.project {
            self.inner
                .dreamer_folders
                .lock()
                .expect("dreamer folders")
                .forgotten
                .remove(&project.id);
            self.inner
                .session_projects
                .lock()
                .expect("session projects")
                .insert(route.session.clone(), project.clone());
            self.inner
                .app_read
                .session_seen(&route.session, project, &request.preset);
            self.touch(&route.session);
            self.inner.legacy_wake.saw(&project.id);
        }
        project_packs::remember_folder(&self.inner, &route, true);
        let key = route.session.clone();
        let epoch = request.statement_epoch.clone();
        {
            let mut workers = self.inner.workers.lock().expect("worker map");
            let slot = self
                .worker_slot(&mut workers, &key)
                .map_err(ModuleError::Gated)?;
            self.running(slot, &key)
                .map_err(ModuleError::Gated)?
                .send(Job::Setup(route, request, features))
                .map_err(|_| ModuleError::Stopped)?;
        }
        set_up.insert(key, SetUp { epoch, preset });
        self.inner
            .setup_count
            .store(set_up.len(), Ordering::Relaxed);
        Ok(SetupAnswer::Ready)
    }

    /// Whether a notice or ride (`kind`) with `conditions` belongs to the
    /// statement epoch of the session's newest Setup, as `set_up` records
    /// it, checked as the statement arrives, before anything else (see the
    /// `statement_order` module). `None` when the session was not set up in
    /// this process. A statement that does not belong is logged here, once.
    /// The caller holds the `set_up` lock and keeps holding it while it
    /// queues an admitted statement.
    fn epoch_verdict(
        set_up: &HashMap<SessionRef, SetUp>,
        session: &SessionRef,
        kind: &str,
        conditions: &cortexkit_role_compaction::notice::Conditions,
    ) -> Option<bool> {
        let held = set_up.get(session)?;
        let admitted = crate::session::epoch_admits(held.epoch.as_deref(), conditions);
        if !admitted {
            tracing::info!(
                session = %session.session,
                %kind,
                statement_epoch = ?conditions.statement_epoch,
                statement_seq = ?conditions.statement_seq,
                setup_epoch = ?held.epoch,
                "ck-mc: session: dropped a statement from a different epoch; asking the runner to set the session up again"
            );
        }
        Some(admitted)
    }

    /// [`Self::epoch_verdict`] under its own lock, for tests that check a
    /// statement and queue it in two steps.
    #[cfg(test)]
    pub(super) fn statement_admitted(
        &self,
        session: &SessionRef,
        kind: &str,
        conditions: &cortexkit_role_compaction::notice::Conditions,
    ) -> Option<bool> {
        let set_up = self.inner.set_up.lock().expect("setup sessions");
        Self::epoch_verdict(&set_up, session, kind, conditions)
    }

    /// `compaction.notice`. Answers at once; the work runs afterwards. A
    /// session ck-mc does not know (it restarted since the runner's Setup)
    /// asks the runner to call Setup again.
    pub fn notice(
        &self,
        session: &SessionRef,
        request: NoticeRequest,
    ) -> Result<NoticeAnswer, ModuleError> {
        self.admit(session)?;
        // The epoch comes first: a notice from another Setup's epoch is
        // dropped before it can advance anything, its notice number
        // included. A session not set up in this process asks for Setup too.
        // Checked and queued under the lock a Setup is recorded and queued
        // under (see `setup`).
        let set_up = self.inner.set_up.lock().expect("setup sessions");
        match Self::epoch_verdict(&set_up, session, "notice", &request.conditions) {
            Some(true) => {}
            None | Some(false) => return Ok(NoticeAnswer::SetupRequired),
        }
        let sent = self.send(session, Job::Notice(request));
        drop(set_up);
        match sent {
            Ok(()) => {
                self.touch(session);
                Ok(NoticeAnswer::Received)
            }
            Err(ModuleError::UnknownSession) => Ok(NoticeAnswer::SetupRequired),
            Err(error) => Err(error),
        }
    }

    /// `compaction.ride`: a view for the coming request, or nothing, within
    /// the runner's deadline. A ride that misses its deadline answers
    /// nothing; the runner then sends with the view it has.
    pub async fn ride(
        &self,
        session: &SessionRef,
        request: RideRequest,
    ) -> Result<RideAnswer, ModuleError> {
        self.admit(session)?;
        let deadline = Duration::from_millis(request.deadline_ms);
        let (reply, answer) = oneshot::channel();
        {
            // A ride from another Setup's epoch is refused as for a session
            // ck-mc does not hold, which makes a live runner set it up
            // again. For a session not set up in this process, a ride
            // naming an epoch or a stamp is refused the same way; one naming
            // neither goes to the session's worker, if there is one, as it
            // always did. Checked and queued under the lock a Setup is
            // recorded and queued under (see `setup`), released before the
            // answer is awaited.
            let unordered = request.conditions.statement_epoch.is_none()
                && request.conditions.statement_seq.is_none();
            let set_up = self.inner.set_up.lock().expect("setup sessions");
            match Self::epoch_verdict(&set_up, session, "ride", &request.conditions) {
                Some(true) => {}
                None if unordered => {}
                None | Some(false) => return Err(ModuleError::UnknownSession),
            }
            self.send(session, Job::Ride(request, reply))?;
        }
        match tokio::time::timeout(deadline, answer).await {
            Ok(Ok(Ok(Some(view)))) => Ok(RideAnswer::View { view }),
            Ok(Ok(Ok(None))) | Err(_) => Ok(RideAnswer::Nothing),
            Ok(Ok(Err(error))) => Err(error),
            Ok(Err(_)) => Err(ModuleError::Stopped),
        }
    }

    /// The `pre_user` hook: what to add to a person's message, within
    /// [`PRE_USER_BUDGET`]. A session ck-mc does not know, or an answer that
    /// misses the budget, adds nothing: the message is never held up. The
    /// hook cannot refuse, so a session a move holds gets nothing added.
    pub async fn pre_user(&self, session: &SessionRef, text: &str, now: u64) -> Addition {
        if self.admit(session).is_err() {
            return Addition::default();
        }
        let (reply, answer) = oneshot::channel();
        let job = Job::PreUser {
            text: text.to_owned(),
            now,
            reply,
        };
        if self.send(session, job).is_err() {
            return Addition::default();
        }
        tokio::time::timeout(PRE_USER_BUDGET, answer)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default()
    }
}
