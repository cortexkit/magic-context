//! Session lifecycle: stop-session handling, wrap-up resume, idle barriers and worker checks.

use super::*;
use crate::session::wrapup_retry::Resumed;

/// How long one round of [`Module::resume_wrapups`] waits for the workers.
const RESUME_ANSWER: Duration = Duration::from_secs(120);
/// After so many tries, about twelve minutes, a wrap-up goes on without its
/// chat's memory pack, as a chat's Setup does. The pack may be gone for good,
/// and a harness switch can be waiting for this wrap-up.
const TRIES_FOR_PACK: u32 = 4;

/// A saved wrap-up that could not go on yet.
#[derive(Debug)]
pub(crate) struct WaitingWrapup {
    pub(crate) session: SessionRef,
    /// How often it was tried.
    pub(crate) tries: u32,
    /// When to try it again, by the wall clock.
    pub(crate) at_ms: i64,
}

impl<C: RunnerClient + Router + Send + Sync + 'static> Module<C> {
    pub(crate) async fn stop_session(
        &self,
        key: cortexkit_role_tool_provider::stop_session::SessionKey,
        request_id: String,
    ) -> Arc<cortexkit_role_tool_provider::stop_session::StopSessionReply> {
        let session = SessionRef::new(key.principal, key.harness, key.session);
        self.inner
            .stop_sessions
            .stop_with(session.clone(), request_id, |mark| {
                let move_holds_chat = || {
                    Some(match self.inner.journal.gate().check(&session) {
                        Ok(()) => false,
                        Err(gated) if gated.code == crate::agent_data::gate::SESSION_MOVING => true,
                        Err(_) => return None,
                    })
                };
                let mut workers = self.inner.workers.lock().expect("worker map");
                let mut moving = move_holds_chat()?;
                let mut saved_target = false;
                if !moving && !workers.contains_key(&session) {
                    // SQLite may have to read a large state even to find its
                    // target. Let unrelated chats dispatch while it does so.
                    drop(workers);
                    saved_target = self
                        .inner
                        .store
                        .as_ref()
                        .is_some_and(|store| store.may_have_wrapup_target(&session));
                    workers = self.inner.workers.lock().expect("worker map");
                    moving = move_holds_chat()?;
                }
                let slot = match workers.entry(session.clone()) {
                    std::collections::hash_map::Entry::Occupied(slot) => slot.into_mut(),
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        // A worker made to hold the stop for an agent-data
                        // move's resume; a harness switch's run discards
                        // every worker of the chat, so none is made for it.
                        if (!moving && !saved_target)
                            || self
                                .inner
                                .journal
                                .gate()
                                .switch_runs(&session.harness, &session.session)
                        {
                            return None;
                        }
                        slot.insert(self.spawn_worker(session.clone()))
                    }
                };
                let (reply, answer) = oneshot::channel();
                self.running(slot, &session)
                    .ok()?
                    .send(Job::WrapupStop(mark, Some(reply)))
                    .ok()?;
                (!moving).then_some(answer)
            })
            .await
    }

    #[cfg(test)]
    pub(crate) fn stop_sessions(&self) -> &Arc<crate::stop_session::Sessions> {
        &self.inner.stop_sessions
    }

    /// The chats whose wrap-up retry job a worker took and ran.
    #[cfg(test)]
    pub(crate) fn wrapup_retries_run(&self) -> Vec<SessionRef> {
        self.inner
            .wrapup_retries_run
            .lock()
            .expect("wrap-up retries")
            .clone()
    }

    /// Whether any worker (running or quiet) is kept for this chat name.
    #[cfg(test)]
    pub(crate) fn has_worker(&self, harness: &str, session: &str) -> bool {
        self.inner
            .workers
            .lock()
            .expect("worker map")
            .keys()
            .any(|key| key.harness == harness && key.session == session)
    }

    /// Whether `key`'s worker gave its place up to what it keeps of the
    /// session (a quiet slot).
    #[cfg(test)]
    pub(crate) fn worker_is_quiet(&self, key: &SessionRef) -> bool {
        matches!(
            self.inner.workers.lock().expect("worker map").get(key),
            Some(Slot::Quiet(_))
        )
    }

    /// Go on with the wrap-ups a restart interrupted, until each of them runs
    /// or has ended. One try at startup is not enough: a runner can't read a
    /// chat until the credential vault is open, which on some computers takes a
    /// person. Nothing else would try again, because such a chat gets no
    /// message while a harness switch waits for its wrap-up.
    pub async fn go_on_with_saved_wrapups(&self) {
        let mut waiting = self.resume_saved_wrapups().await;
        while let Some(next) = waiting.iter().map(|wrapup| wrapup.at_ms).min() {
            let now = crate::summary::account_wait::now_ms();
            if now < next {
                // Tokio's clock stands still while the computer sleeps, so the
                // wall clock is read again after a minute at the latest.
                let left = Duration::from_millis(next.saturating_sub(now) as u64);
                tokio::time::sleep(left.min(Duration::from_secs(60))).await;
                continue;
            }
            let (due, later): (Vec<_>, Vec<_>) =
                waiting.into_iter().partition(|wrapup| wrapup.at_ms <= now);
            waiting = later;
            waiting.extend(self.resume_wrapups(due).await);
        }
    }

    /// Try each saved wrap-up once, and return those to try again later. The
    /// scan does not hold the store connection that chat jobs use.
    pub(crate) async fn resume_saved_wrapups(&self) -> Vec<WaitingWrapup> {
        let Some(store) = &self.inner.store else {
            return Vec::new();
        };
        let path = store.path.clone();
        let keys = tokio::task::spawn_blocking(move || Store::saved_wrapups(&path))
            .await
            .map_err(|error| error.to_string())
            .and_then(|keys| keys.map_err(|error| error.to_string()));
        let keys = match keys {
            Ok(keys) => keys,
            Err(error) => {
                tracing::warn!(%error, "ck-mc: could not read saved wrap-ups at startup");
                return Vec::new();
            }
        };
        let saved = keys.into_iter().map(|session| WaitingWrapup {
            session,
            tries: 0,
            at_ms: 0,
        });
        self.resume_wrapups(saved.collect()).await
    }

    /// Queue `wrapups` in their chats' workers and wait for the answers. A chat
    /// that a move or a harness switch holds is left to whoever holds it.
    pub(crate) async fn resume_wrapups(&self, wrapups: Vec<WaitingWrapup>) -> Vec<WaitingWrapup> {
        let mut answers = Vec::new();
        for wrapup in wrapups {
            let key = wrapup.session.clone();
            let mut workers = self.inner.workers.lock().expect("worker map");
            let gate = self.inner.journal.gate();
            if gate.check(&key).is_err() || gate.switch_runs(&key.harness, &key.session) {
                continue;
            }
            if let Ok(slot) = self.worker_slot(&mut workers, &key) {
                if let Ok(worker) = self.running(slot, &key) {
                    let (reply, answer) = oneshot::channel();
                    let without_pack = wrapup.tries >= TRIES_FOR_PACK;
                    let job = Job::ResumeWrapup {
                        reply,
                        without_pack,
                    };
                    if worker.send(job).is_ok() {
                        answers.push((wrapup, answer));
                    }
                }
            }
        }
        // One bound for all: a worker that holds the job until it can read the
        // chat's stores must not keep the others from being tried again.
        let answered_by = tokio::time::Instant::now() + RESUME_ANSWER;
        let mut waiting = Vec::new();
        for (wrapup, answer) in answers {
            let at_ms = match tokio::time::timeout_at(answered_by, answer).await {
                // Without an answer the chat was taken over, or its worker ended.
                Ok(Ok(Resumed::Settled) | Err(_)) => continue,
                Ok(Ok(Resumed::WaitsUntil(at_ms))) => at_ms,
                Ok(Ok(Resumed::Unreadable)) | Err(_) => {
                    let minutes = (1_i64 << wrapup.tries.min(3)).min(5);
                    crate::summary::account_wait::now_ms().saturating_add(minutes * 60_000)
                }
            };
            waiting.push(WaitingWrapup {
                tries: wrapup.tries.saturating_add(1),
                at_ms,
                ..wrapup
            });
        }
        waiting
    }

    /// Wait for eventual message search indexing, outside the session worker.
    pub async fn search_idle(&self, session: &SessionRef) -> Result<(), String> {
        match &self.inner.search {
            Some(search) => search.idle(session).await,
            None => Ok(()),
        }
    }

    #[cfg(feature = "notice-cost-timing")]
    pub fn pause_search_measurement(&self, paused: bool) {
        if let Some(search) = &self.inner.search {
            search.pause(paused);
        }
    }

    /// Wait until the session's worker has handled every job sent before,
    /// and every summarizer run has ended and been handled. Tests use it to
    /// make a run deterministic, the way a real runner's model time gives
    /// ck-mc time to finish.
    pub async fn idle(&self, session: &SessionRef) -> Result<(), ModuleError> {
        self.idle_foreground(session).await?;
        self.search_idle(session).await.map_err(ModuleError::Tool)
    }

    #[cfg(test)]
    pub(crate) async fn historian_idle(&self) -> Option<Result<(), String>> {
        self.inner.search.as_ref().unwrap().historian_idle().await
    }

    /// Drain foreground work only. Background indexing is fenced separately
    /// when a test needs search results rather than an applied compaction view.
    pub async fn idle_foreground(&self, session: &SessionRef) -> Result<(), ModuleError> {
        loop {
            self.barrier(session)?
                .await
                .map_err(|_| ModuleError::Stopped)?;
            if *self.inner.summaries_running.lock().expect("summary count") == 0 {
                // A run that just ended queued its result before the count
                // dropped; one more round handles it.
                return self
                    .barrier(session)?
                    .await
                    .map_err(|_| ModuleError::Stopped);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[cfg(test)]
    pub(crate) async fn retry_test_barrier(&self, session: &SessionRef) -> bool {
        self.barrier(session).unwrap().await.unwrap();
        self.inner.runs.running(session)
    }

    #[cfg(test)]
    pub(crate) fn stretches_quiet_for_test(&self) -> bool {
        self.inner.worker_stretches_quiet.load(Ordering::Relaxed)
    }

    /// Drop the in-memory state kept for quiet sessions (their transcript
    /// index and last view) once it has gone unused too long, even when no
    /// new operation arrives to trigger the check.
    pub fn spawn_quiet_carry_sweep(&self) {
        let inner = Arc::downgrade(&self.inner);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(QUIET_CARRY_SWEEP).await;
                let Some(inner) = inner.upgrade() else { break };
                Self::expire_quiet(&inner, tokio::time::Instant::now());
            }
        });
    }

    pub(super) fn expire_quiet(inner: &Inner<C>, now: tokio::time::Instant) {
        let expired = {
            let mut set_up = inner.set_up.lock().expect("setup sessions");
            let mut workers = inner.workers.lock().expect("worker map");
            let keys: Vec<_> = workers
                .iter()
                .filter_map(|(key, slot)| match slot {
                    Slot::Quiet(quiet)
                        if now.duration_since(quiet.idle_since) >= QUIET_CARRY_TTL =>
                    {
                        Some(key.clone())
                    }
                    _ => None,
                })
                .collect();
            keys.into_iter()
                .map(|key| {
                    let slot = workers.remove(&key).expect("expired worker");
                    Self::forget_setup(inner, &mut set_up, &key, SessionDrop::Idle);
                    (key, slot)
                })
                .collect::<Vec<_>>()
        };
        // Drop the transcript and view outside the worker lock.
        for (key, slot) in expired {
            let Slot::Quiet(quiet) = slot else {
                unreachable!("only parked carries expire")
            };
            tracing::info!(
                runner = %key.runner,
                harness = %key.harness,
                session = %key.session,
                idle_secs = %now.duration_since(quiet.idle_since).as_secs(),
                "ck-mc: session: dropped its quiet carry after being idle without a job"
            );
        }
    }
}
