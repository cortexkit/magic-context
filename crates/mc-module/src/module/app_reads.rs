//! Reads for the apps and context readers: requests, watches, admission gates and checkpoints.

use super::*;

impl<C: RunnerClient + Router + Send + Sync + 'static> Module<C> {
    /// App requests read an independent projection, never a session job.
    pub fn app_read(&self) -> &crate::app_read::AppRead {
        &self.inner.app_read
    }

    /// Observe the app reader closing its store connections after its last sender drops.
    /// The returned receiver does not keep the module or reader alive.
    /// If the reader has already exited, the receiver is immediately disconnected.
    #[doc(hidden)]
    pub fn observe_app_reader_exit(&self) -> std::sync::mpsc::Receiver<()> {
        self.inner.app_read.observe_exit()
    }

    /// An app read, refused for a session a move holds before the
    /// projection is asked.
    pub async fn app_request(
        &self,
        method: &str,
        params: Value,
    ) -> Result<Value, cortexkit_role_compaction::wire::Refusal> {
        self.app_gate(&params)?;
        if method == crate::app_read::docs::METHOD {
            // A proposal read stores the status the documents show, so it is
            // answered from the writable store, not the read-only replica.
            let known = match params.get("project").and_then(Value::as_str) {
                Some(project) => self.inner.app_read.knows_project(project).await,
                None => false,
            };
            return crate::app_read::docs::read(self.inner.db.as_deref(), known, &params);
        }
        if method == crate::app_read::FIT_METHOD {
            let result = self.inner.app_read.read(method, params.clone()).await?;
            // A move may begin while the fit lane is counting memories.
            self.app_gate(&params)?;
            return Ok(result);
        }
        if !matches!(method, "context.head" | "context.head_section") {
            return self.inner.app_read.read(method, params).await;
        }
        let result = self.inner.app_read.read(method, params.clone()).await;
        match result {
            Err(refusal) if refusal.code == "head_not_ready" => {
                crate::app_read::idle::fetch(
                    &self.inner.app_read,
                    self.inner.client.as_ref(),
                    method,
                    params,
                )
                .await
            }
            result => result,
        }
    }

    /// An app watch, refused when it names a session a move holds.
    pub async fn app_watch(
        &self,
        caller: String,
        params: Value,
    ) -> Result<crate::app_read::Subscription, cortexkit_role_compaction::wire::Refusal> {
        self.app_gate(&params)?;
        self.inner.app_read.watch(caller, params).await
    }

    /// Check `session` first, then `scope.session`, then each `sessions`
    /// entry in array order. The first refusal echoes the named reference;
    /// malformed names are left for the read handler to refuse. App reads serve
    /// rows every runner of a session shares, so the gate matches on harness
    /// and session id regardless of the named runner.
    pub(super) fn app_gate(
        &self,
        params: &Value,
    ) -> Result<(), cortexkit_role_compaction::wire::Refusal> {
        let gate = self.inner.journal.gate();
        let named = [
            params.get("session"),
            params.get("scope").and_then(|scope| scope.get("session")),
        ];
        let listed = params
            .get("sessions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten();
        for session in named.into_iter().flatten().chain(listed) {
            let (Some(harness), Some(id)) = (
                session.get("harness").and_then(Value::as_str),
                session.get("session").and_then(Value::as_str),
            ) else {
                continue;
            };
            gate.check_any_runner(harness, id).map_err(|gated| {
                // Keep the existing not-found refusal. Add the deletion cause
                // only once deletion has begun, not while deciding what to keep.
                if gated.retired {
                    let refusal = crate::app_read::error(
                        "session_not_found",
                        "No session matches the reference.",
                    );
                    let deleting = gated
                        .detail
                        .as_ref()
                        .and_then(|detail| detail.get("retired"))
                        .and_then(Value::as_str)
                        == Some("deleting");
                    return if deleting {
                        crate::causes::attach(refusal, crate::causes::chat_being_deleted())
                    } else {
                        refusal
                    };
                }
                let mut refusal = gated.refusal();
                // The gate's detail is an object today. If that ever changes,
                // the refusal goes out as the gate made it: an app read must
                // never take the module down over a missing extra field.
                if let Some(detail) = refusal
                    .detail
                    .get_or_insert_with(|| Value::Object(Default::default()))
                    .as_object_mut()
                {
                    detail.entry("session").or_insert_with(|| session.clone());
                }
                refusal
            })?;
        }
        Ok(())
    }

    /// The module installed the session's rows here (an agent-data move or
    /// restore, a legacy import, a harness switch's move): the app reads
    /// know the session from now on, before its first Setup.
    pub(crate) fn app_installed(&self, session: &SessionRef) {
        self.inner.app_read.installed(session);
    }

    pub(crate) fn app_move_removed(&self, session: &SessionRef) {
        self.inner
            .app_read
            .forget_session(session, crate::app_read::ForgetScope::Runner);
    }

    /// Context reads use a separate read-only worker so they cannot delay session work.
    pub fn context_read(&self) -> &crate::context_read::ContextRead {
        &self.inner.context_read
    }

    /// `context.recent`, once the context read service admitted it, asked of
    /// the session's worker: only the worker holds the session's transcript
    /// index. The request names no runner, so a live worker of the harness
    /// and session answers, the first by runner name when several do. When
    /// no worker is live but sessions.db holds the session's saved state, a
    /// worker is started for it, as for a command run, and the read restores
    /// the session from that state.
    pub(crate) async fn recent(
        &self,
        recent: crate::context_read::Recent,
    ) -> Result<Value, cortexkit_role_compaction::wire::Refusal> {
        // A quiet session's slot counts as live: sending to it resumes the
        // session from what it kept, as for any other job.
        let live = self
            .inner
            .workers
            .lock()
            .expect("worker map")
            .keys()
            .filter(|key| key.harness == recent.harness && key.session == recent.session)
            .min_by(|a, b| a.runner.cmp(&b.runner))
            .cloned();
        let key = match live {
            Some(key) => key,
            None => self
                .inner
                .context_read
                .saved_runners(&recent)
                .await?
                .into_iter()
                .map(|runner| SessionRef::new(runner, &recent.harness, &recent.session))
                .find(|key| {
                    self.inner
                        .store
                        .as_ref()
                        .is_some_and(|store| store.may_have_state(key))
                })
                .ok_or_else(crate::context_read::unknown_session)?,
        };
        let worker = {
            let mut workers = self.inner.workers.lock().expect("worker map");
            let slot = self
                .worker_slot(&mut workers, &key)
                .map_err(|gated| gated.refusal())?;
            self.running(slot, &key).map_err(|gated| gated.refusal())?
        };
        let (reply, answer) = oneshot::channel();
        // A worker that stops before answering was released by a move; the
        // caller's next read finds the session gone or held.
        worker
            .send(Job::Recent {
                budget: recent.budget,
                reply,
            })
            .map_err(|_| crate::context_read::transcript_pending())?;
        answer
            .await
            .map_err(|_| crate::context_read::transcript_pending())?
    }

    /// Best-effort checkpointing after the serving connection ends. Queue all
    /// sessions first, so one busy runner cannot keep the others from flushing.
    pub async fn flush_app_snapshots(&self) {
        let answers: Vec<_> = {
            let workers = self.inner.workers.lock().expect("worker map");
            // A quiet session saved everything before its worker stopped.
            workers
                .values()
                .filter_map(|slot| {
                    let Slot::Running(worker) = slot else {
                        return None;
                    };
                    let (reply, answer) = oneshot::channel();
                    worker
                        .send(Job::AppCheckpoint { flush: Some(reply) })
                        .ok()
                        .map(|()| answer)
                })
                .collect()
        };
        // The daemon may force an exit after its drain budget. A stuck session
        // must not extend process shutdown; signal termination has no flush hook.
        if tokio::time::timeout(Duration::from_secs(2), async {
            for answer in answers {
                let _ = answer.await;
            }
        })
        .await
        .is_err()
        {
            tracing::warn!("ck-mc: timed out flushing app checkpoints on shutdown");
        }
    }
}
