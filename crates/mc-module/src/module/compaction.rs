//! Setup, notices and rides from the runner, their statement epochs, and the `pre_user` hook.

use super::*;

const FIRST_VIEW_SETUP_WAIT: Duration = Duration::from_millis(1_200);

/// A queued Setup may give the runner its first view before answering. The
/// worker owns the completion sender, including while its job is in a queue.
pub(crate) struct SetupWait {
    done: oneshot::Receiver<()>,
    session_live: watch::Receiver<()>,
    module_live: watch::Receiver<()>,
    deadline: tokio::time::Instant,
}

pub(crate) struct QueuedSetup {
    pub(super) wait: Option<SetupWait>,
    answer: SetupAnswer,
}

impl SetupWait {
    pub(crate) async fn answer(
        queued: Result<QueuedSetup, ModuleError>,
    ) -> Result<SetupAnswer, ModuleError> {
        let queued = queued?;
        if let Some(wait) = queued.wait {
            wait.ready().await;
        }
        Ok(queued.answer)
    }

    pub(crate) async fn ready(mut self) {
        tokio::select! {
            _ = &mut self.done => {},
            _ = self.session_live.changed() => {},
            _ = self.module_live.changed() => {},
            _ = tokio::time::sleep_until(self.deadline) => {},
        }
    }
}

use cortexkit_role_compaction::notice::NoticeAnswer;
use cortexkit_role_compaction::ride::RideAnswer;
use cortexkit_role_compaction::setup::SetupAnswer;

impl<C: RunnerClient + Router + Send + Sync + 'static> Module<C> {
    pub(super) fn hold_personal_project(&self, route: &Route) -> Result<(), ModuleError> {
        let (Some(db), Some(project)) = (&self.inner.db, &route.project) else {
            return Ok(());
        };
        if !route.personal()
            || route.personal_worker()
            || self.inner.project_checks.confirmed_managed(&project.id)
        {
            return Ok(());
        }
        // The background search index checks live chat ownership inside each write transaction.
        // Release the setup locks before taking the store connection here.
        let managed = {
            let setups = self.inner.set_up.lock().expect("setup sessions");
            let projects = self
                .inner
                .session_projects
                .lock()
                .expect("session projects");
            projects.iter().any(|(key, other)| {
                key != &route.session
                    && other.id == project.id
                    && setups.get(key).is_some_and(|setup| !setup.personal)
            })
        };
        if managed {
            return Ok(());
        }
        db.with_connection(|conn| {
            crate::personal::projects::hold_without_agent(conn, &project.id, &route.session)
        })
        .map_err(|_| ModuleError::LocalProjectUnavailable)
    }

    /// Queue a Setup without waiting for its worker. Wire callers use the
    /// optional wait returned by `queue_setup` instead.
    pub fn setup(&self, route: Route, request: SetupRequest) -> Result<SetupAnswer, ModuleError> {
        self.queue_setup(route, request).map(|queued| queued.answer)
    }

    /// In-process equivalent of the wire Setup, including its first-view wait.
    pub async fn setup_ready(
        &self,
        route: Route,
        request: SetupRequest,
    ) -> Result<SetupAnswer, ModuleError> {
        SetupWait::answer(self.queue_setup(route, request)).await
    }

    pub(crate) fn queue_setup(
        &self,
        route: Route,
        mut request: SetupRequest,
    ) -> Result<QueuedSetup, ModuleError> {
        use crate::agent_data::gate::SetupMoves;

        // A Setup which arrived before the pause is not proof of reconnection.
        let after_disconnect = route.personal()
            && self
                .inner
                .personal_background
                .paused(&route.session.harness);
        let deadline = tokio::time::Instant::now() + FIRST_VIEW_SETUP_WAIT;
        let gate = self.inner.journal.gate();
        gate.check_journal(&route.session)
            .map_err(ModuleError::Gated)?;
        if route.personal_worker() {
            request.preset = crate::catalog::Preset::Worker.as_str().to_owned();
        } else if route.personal() && preset::features(&request.preset).is_some() {
            self.hold_personal_project(&route)?;
        }
        if after_disconnect && preset::features(&request.preset).is_some() {
            if let Some(db) = &self.inner.db {
                if let Err(error) = self
                    .inner
                    .personal_background
                    .setup(db, &route.session.harness)
                {
                    tracing::warn!(%error, "ck-mc: could not resume personal background work at Setup");
                }
            }
        }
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
        let settings = route_settings(
            &self.inner.config,
            &route,
            &format!("{}/{}", request.model.provider, request.model.model),
            request
                .context_window
                .saturating_sub(request.output_reserve),
        );
        let asked = route.personal().then(|| {
            let folder =
                crate::route::memory_folder(route.project.as_ref(), route.workdir.as_deref());
            (
                folder.map(str::to_owned),
                crate::management::personal(&self.inner.config, folder),
            )
        });
        let desired = asked.as_ref().map_or_else(
            || crate::management::manages(&settings, route.project.as_ref().map(|p| p.id.as_str())),
            |(_, desired)| *desired,
        );
        let management = desired.negotiate(request.host_can_compact);
        if desired != management {
            tracing::info!(session = %route.session.session, "ck-mc: the runner did not offer to compact; managing the session instead");
        }
        self.inner.client.runner_setup(&route.session.runner);
        if let Some(project) = route.project.as_ref().filter(|project| {
            project.id != crate::memory_levels::SUMMARY_ONLY_STAGE_KEY
                && management != crate::management::Management::Nothing
        }) {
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
            self.touch(&route.session, true);
            self.inner.legacy_wake.saw(&project.id);
        }
        project_packs::remember_folder(&self.inner, &route, true);
        let answer = management.answer(request.host_can_compact);
        let key = route.session.clone();
        let (view_seen, live) = set_up.get(&key).map_or_else(
            || (Arc::new(AtomicBool::new(false)), watch::channel(()).0),
            |held| (Arc::clone(&held.view_seen), held.live.clone()),
        );
        if request.applied_view.is_some() {
            view_seen.store(true, Ordering::Relaxed);
        }
        let (done, wait) = if request.view_in_setup == Some(true)
            && management.managed()
            && features.summarizer
            && !view_seen.load(Ordering::Relaxed)
        {
            let (done, answer) = oneshot::channel();
            (
                Some(done),
                Some(SetupWait {
                    done: answer,
                    session_live: live.subscribe(),
                    module_live: self.inner.stretch_live.clone(),
                    deadline,
                }),
            )
        } else {
            (None, None)
        };
        let record = SetUp {
            epoch: request.statement_epoch.clone(),
            preset,
            management,
            asked,
            host_can_compact: request.host_can_compact,
            catalog: None,
            personal: route.personal(),
            view_seen: Arc::clone(&view_seen),
            live,
        };
        {
            let mut workers = self.inner.workers.lock().expect("worker map");
            let slot = self
                .worker_slot(&mut workers, &key)
                .map_err(ModuleError::Gated)?;
            let worker = self.running(slot, &key).map_err(ModuleError::Gated)?;
            // A worker can start writing as soon as its Setup is queued.
            // Publish the chat's provenance while the admission lock is held.
            let prior = set_up.insert(key.clone(), record);
            #[cfg(test)]
            PERSONAL_MARK_BEFORE_SETUP.with(|mark| {
                if let Some(mark) = mark.take() {
                    mark.set(Some(set_up.get(&key).is_some_and(|setup| setup.personal)));
                }
            });
            if worker
                .send(Job::Setup(
                    Box::new(route),
                    request,
                    features,
                    management,
                    view_seen,
                    done,
                ))
                .is_err()
            {
                if let Some(prior) = prior {
                    set_up.insert(key.clone(), prior);
                } else {
                    set_up.remove(&key);
                }
                return Err(ModuleError::Stopped);
            }
        }
        self.inner
            .setup_count
            .store(set_up.len(), Ordering::Relaxed);
        Ok(QueuedSetup { wait, answer })
    }

    /// How a person's own chat is managed under the settings of `folder` as
    /// they are now. The chat itself follows a change only with its next
    /// message, but its window must show the change at once.
    pub(crate) fn managed_as(
        &self,
        session: &SessionRef,
        folder: Option<&str>,
    ) -> crate::management::Management {
        let asked = crate::management::personal(&self.inner.config, folder);
        let set_up = self.inner.set_up.lock().expect("setup sessions");
        match set_up.get(session) {
            Some(setup) => asked.negotiate(setup.host_can_compact),
            None => asked,
        }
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
        self.notice_with_scope(session, request, None)
    }

    pub(crate) fn notice_with_scope(
        &self,
        session: &SessionRef,
        request: NoticeRequest,
        personal: Option<bool>,
    ) -> Result<NoticeAnswer, ModuleError> {
        self.admit(session)?;
        // The epoch comes first: a notice from another Setup's epoch is
        // dropped before it can advance anything, its notice number
        // included. A session not set up in this process asks for Setup too.
        // Checked and queued under the lock a Setup is recorded and queued
        // under (see `setup`).
        let set_up = self.inner.set_up.lock().expect("setup sessions");
        if personal
            .zip(set_up.get(session))
            .is_some_and(|(stamp, setup)| stamp != setup.personal)
        {
            return Ok(NoticeAnswer::SetupRequired);
        }
        match Self::epoch_verdict(&set_up, session, "notice", &request.conditions) {
            Some(true) => {}
            None | Some(false) => return Ok(NoticeAnswer::SetupRequired),
        }
        // Only a Setup decides who compacts a chat, and an app that is opened
        // again doesn't always send one. So a person who switches Magic
        // Context on or off gets it with the chat's next message.
        if let Some((folder, asked)) = set_up.get(session).and_then(|setup| setup.asked.as_ref()) {
            let now = crate::management::personal(&self.inner.config, folder.as_deref());
            if now != *asked {
                tracing::info!(session = %session.session, before = ?asked, ?now, "ck-mc: session: the person's settings changed who compacts this chat; asking the runner to set it up again");
                return Ok(NoticeAnswer::SetupRequired);
            }
        }
        let sent = self.send(session, Job::Notice(request));
        drop(set_up);
        match sent {
            Ok(()) => {
                self.touch(session, false);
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
        self.ride_with_scope(session, request, None).await
    }

    pub(crate) async fn ride_with_scope(
        &self,
        session: &SessionRef,
        request: RideRequest,
        personal: Option<bool>,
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
            if personal.is_some_and(|stamp| {
                set_up
                    .get(session)
                    .map_or(stamp, |setup| stamp != setup.personal)
            }) {
                return Err(ModuleError::UnknownSession);
            }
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
        self.pre_user_with_owner(session, text, now, None).await
    }

    pub(crate) async fn pre_user_on_route(&self, route: &Route, text: &str, now: u64) -> Addition {
        self.pre_user_with_owner(&route.session, text, now, Some(route.spend_owner()))
            .await
    }

    async fn pre_user_with_owner(
        &self,
        session: &SessionRef,
        text: &str,
        now: u64,
        owner: Option<crate::spend::Owner>,
    ) -> Addition {
        if self.admit(session).is_err() {
            return Addition::default();
        }
        let (reply, answer) = oneshot::channel();
        let job = Job::PreUser {
            owner,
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

#[cfg(test)]
thread_local! {
    static PERSONAL_MARK_BEFORE_SETUP: std::cell::Cell<Option<PersonalMarkProbe>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
type PersonalMarkProbe = std::rc::Rc<std::cell::Cell<Option<bool>>>;

#[cfg(test)]
mod tests;
