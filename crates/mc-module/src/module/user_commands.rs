//! User commands (preview, run, describe) and the local dreamer and summary labs.

use super::*;

impl<C: RunnerClient + Router + Send + Sync + 'static> Module<C> {
    pub(crate) fn lab_child(
        &self,
        route: &Route,
    ) -> Result<Arc<crate::dreamer::lab::Lab>, crate::dreamer::ChildRouteMiss> {
        self.inner.labs.get(route)
    }

    pub(crate) async fn lab_command(&self, body: &[u8]) -> Result<Value, subc_protocol::ErrorBody> {
        let path = crate::user_commands::dreamer::lab_path(body)?;
        let (Some(live), Some(engine)) = (&self.inner.db, &self.inner.dreamer) else {
            return Err(subc_protocol::ErrorBody::new(
                "unavailable",
                "the dreamer runtime is unavailable",
            ));
        };
        let start =
            crate::dreamer::lab::CommandStart::load(&path, &live.path, self.inner.labs.clone())
                .await
                .map_err(|error| subc_protocol::ErrorBody::new("invalid_params", error))?;
        let config = self.inner.config.clone();
        let reply = serde_json::json!({"outcome": "started", "out_dir": start.out_dir()});
        engine.spawn(start.execute_with(
            self.inner.client.clone(),
            self.inner.labs.clone(),
            live.clone(),
            move |root, project| {
                let settings = config.resolve_for_project(root.to_str(), Some(project), "", 0);
                (settings.embedding, settings.rerank)
            },
        ));
        Ok(reply)
    }

    pub(crate) async fn summary_lab_command(
        &self,
        body: &[u8],
    ) -> Result<Value, subc_protocol::ErrorBody> {
        let path = crate::user_commands::dreamer::lab_path(body)?;
        let source = self
            .inner
            .db
            .as_ref()
            .map(|db| db.path.clone())
            .ok_or_else(|| subc_protocol::ErrorBody::new("unavailable", "mc.db is unavailable"))?;
        let spec = tokio::task::spawn_blocking(move || run::lab::Spec::load(&path))
            .await
            .map_err(|error| subc_protocol::ErrorBody::new("unavailable", error.to_string()))?
            .map_err(|error| subc_protocol::ErrorBody::new("invalid_params", error))?;
        let reply = serde_json::json!({"outcome":"started", "out_dir":spec.out_dir});
        let module = self.clone();
        let chat_sources = Self::chat_source_reader(&self.inner, true);
        tokio::spawn(async move {
            crate::summary::two_pass::turn_two::with_chat_sources(
                chat_sources,
                None,
                run::lab::execute(module.inner.client.as_ref(), &module, &source, spec),
            )
            .await;
        });
        Ok(reply)
    }

    pub(crate) async fn summary_lab_session(
        &self,
        case: &run::lab::Case,
    ) -> Result<run::lab::SessionInput, String> {
        let key = {
            let workers = self.inner.workers.lock().expect("worker map");
            let mut matching = workers.iter().filter(|(key, slot)| {
                key.session == case.session
                    && key.harness == case.harness
                    && matches!(slot, Slot::Running(_))
            });
            let (key, _) = matching
                .next()
                .ok_or("the module does not hold a running worker for this session")?;
            if matching.next().is_some() {
                return Err("the session matches more than one runner".into());
            }
            key.clone()
        };
        let (reply, answer) = oneshot::channel();
        self.send_running(
            &key,
            Job::SummaryLab {
                from: case.from,
                until: case.until,
                reply,
            },
        )
        .map_err(|error| format!("{error:?}"))?;
        tokio::time::timeout(Duration::from_secs(30), answer)
            .await
            .map_err(|_| "worker did not answer")?
            .map_err(|_| "worker stopped")?
    }

    #[cfg(test)]
    pub(crate) async fn command_request(
        &self,
        principal: &subc_protocol::Principal,
        body: &[u8],
    ) -> Result<Value, subc_protocol::ErrorBody> {
        self.command_request_with_check(
            principal,
            body,
            crate::user_commands::delete_approval::Check::NoRoute,
        )
        .await
    }

    #[cfg(test)]
    pub(crate) fn stop_delete_at(&self, point: crate::user_commands::owner::DeleteCrash) {
        *self.inner.pending_delete.crash.lock().unwrap() = Some(point);
    }

    #[cfg(test)]
    pub(crate) fn observe_delete_joins(&self) -> mpsc::UnboundedReceiver<()> {
        let (joined, receiver) = mpsc::unbounded_channel();
        *self.inner.pending_delete.joins.lock().unwrap() = Some(joined);
        receiver
    }

    #[cfg(test)]
    pub(crate) async fn command_request_with_check(
        &self,
        principal: &subc_protocol::Principal,
        body: &[u8],
        check: crate::user_commands::delete_approval::Check<'_>,
    ) -> Result<Value, subc_protocol::ErrorBody> {
        self.command_request_with_computer(principal, body, check, std::future::ready(None))
            .await
    }

    pub(crate) async fn command_request_with_computer(
        &self,
        principal: &subc_protocol::Principal,
        body: &[u8],
        check: crate::user_commands::delete_approval::Check<'_>,
        computer: impl std::future::Future<Output = Option<String>> + Send,
    ) -> Result<Value, subc_protocol::ErrorBody> {
        let result = self
            .command_request_inner(principal, body, check, computer)
            .await;
        crate::user_commands::audit(body, &result);
        result
    }

    async fn command_request_inner(
        &self,
        principal: &subc_protocol::Principal,
        body: &[u8],
        check: crate::user_commands::delete_approval::Check<'_>,
        computer: impl std::future::Future<Output = Option<String>> + Send,
    ) -> Result<Value, subc_protocol::ErrorBody> {
        use crate::user_commands as commands;
        cortexkit_role_user_commands::check_admission(principal, false, false)?;
        let Some(request) = commands::decode(body)? else {
            return serde_json::to_value(commands::describe())
                .map_err(|_| commands::invalid("reply"));
        };
        self.command_on_bound_subject(request, check, computer)
            .await
    }

    pub(crate) async fn command_on_bound_subject(
        &self,
        request: crate::user_commands::Request,
        check: crate::user_commands::delete_approval::Check<'_>,
        computer: impl std::future::Future<Output = Option<String>> + Send,
    ) -> Result<Value, subc_protocol::ErrorBody> {
        self.command_scoped(request, check, computer, false).await
    }

    pub(crate) async fn command_on_personal_chat(
        &self,
        request: crate::user_commands::Request,
    ) -> Result<Value, subc_protocol::ErrorBody> {
        self.command_scoped(
            request,
            crate::user_commands::delete_approval::Check::NoRoute,
            std::future::ready(None),
            true,
        )
        .await
    }

    pub(crate) async fn command_on_personal_project(
        &self,
        request: crate::user_commands::Request,
        chat: &SessionRef,
        project: &str,
    ) -> Result<Value, subc_protocol::ErrorBody> {
        let Some((db, engine)) = self.inner.db.as_ref().zip(self.inner.app_dreamer.as_ref()) else {
            return Err(crate::user_commands::owner::unavailable_error());
        };
        let Some(crate::store::PersonalNightlyChat::Identified {
            project: Some(scoped_project),
            folder: Some(folder),
            ..
        }) = self
            .personal_nightly_chats()
            .await
            .and_then(|mut chats| chats.remove(chat))
        else {
            return Err(crate::personal::setup_required());
        };
        if scoped_project != project || engine.app_chat_deleted(db, chat) {
            return Err(crate::personal::setup_required());
        }
        if !self
            .inner
            .config
            .personal_project_allows_manual_dreamer(&folder)
        {
            return Err(crate::user_commands::owner::unavailable_error());
        }
        let profile = self
            .personal_dreamer_profile(chat, project, &folder)
            .await
            .map_err(|reason| {
                tracing::info!(
                    session = %chat.session,
                    reason = %reason,
                    "ck-mc: a personal chat's nightly command can't run now"
                );
                crate::user_commands::owner::unavailable_error()
            })?;
        engine.remember_personal_project(
            project,
            &folder,
            profile,
            &self.inner.config.personal_manual_dreamer(),
        );
        self.owner_command(
            request,
            crate::user_commands::delete_approval::Check::NoRoute,
            std::future::ready(None),
            Some(chat),
        )
        .await
    }

    pub(super) fn personal_setup(&self, key: &SessionRef) -> bool {
        let setups = self.inner.set_up.lock().expect("setup sessions");
        if let Some(setup) = setups.get(key) {
            return setup.personal;
        }
        self.inner
            .store
            .as_ref()
            .and_then(|store| store.read_state(key).ok().flatten())
            .and_then(|saved| saved.chat_scope)
            .is_some_and(|scope| scope.personal)
    }

    async fn command_scoped(
        &self,
        request: crate::user_commands::Request,
        check: crate::user_commands::delete_approval::Check<'_>,
        computer: impl std::future::Future<Output = Option<String>> + Send,
        personal_setup: bool,
    ) -> Result<Value, subc_protocol::ErrorBody> {
        use crate::user_commands as commands;
        let Some(key) = request.key() else {
            if personal_setup {
                return Err(crate::personal::setup_required());
            }
            return self.owner_command(request, check, computer, None).await;
        };
        if personal_setup && !self.personal_setup(&key) {
            return Err(crate::personal::setup_required());
        }
        // "Summarize history" previewed for a chat that is not in memory:
        // answered from its saved state, with no worker and no read of the
        // chat's transcript from its runner,
        // because a preview is a local, bounded read.
        if let commands::Request::Preview(preview) = &request {
            if preview.id == "wrapup" {
                if let Some(answer) = self.cold_wrapup_preview(&key, preview, personal_setup) {
                    return answer;
                }
            }
        }
        // A Run restores, from its saved state, a session no worker holds;
        // other commands answer such a session as one ck-mc doesn't hold.
        // A session a move holds is never restored: its worker would only
        // refuse the command, and would then keep the session counted as
        // running in this process until the move ends.
        let restores = matches!(&request, commands::Request::Run(_))
            && !self
                .inner
                .workers
                .lock()
                .expect("worker map")
                .contains_key(&key)
            && self
                .inner
                .store
                .as_ref()
                .is_some_and(|store| store.may_have_state(&key));
        if restores && self.admit(&key).is_err() {
            return Err(session_moving_command());
        }
        let (reply, answer) = oneshot::channel();
        let unsent = {
            let mut workers = self.inner.workers.lock().expect("worker map");
            if restores && self.worker_slot(&mut workers, &key).is_err() {
                return Err(session_moving_command());
            }
            match workers.get_mut(&key) {
                Some(slot) => {
                    self.running(slot, &key)
                        .map_err(|_| session_moving_command())?
                        .send(Job::Command {
                            request,
                            personal_setup,
                            reply,
                        })
                        .map_err(|_| commands::invalid("subject"))?;
                    None
                }
                None => Some(request),
            }
        };
        if let Some(request) = unsent {
            return commands::execute(
                None,
                self.inner.client.as_ref(),
                &Settings::default(),
                request,
            )
            .await;
        }
        answer.await.map_err(|_| commands::invalid("subject"))?
    }

    /// The `wrapup` preview of `key` when no worker holds it and the store
    /// has its saved state: one keyed read of that row and one indexed read
    /// of how many summaries it has and its newest one. `None` (the ordinary
    /// preview answers) for a chat with a worker or without saved state, or
    /// when the summaries could not be read.
    fn cold_wrapup_preview(
        &self,
        key: &SessionRef,
        request: &cortexkit_role_user_commands::ModulePreviewRequest,
        personal_setup: bool,
    ) -> Option<Result<Value, subc_protocol::ErrorBody>> {
        if self
            .inner
            .workers
            .lock()
            .expect("worker map")
            .contains_key(key)
        {
            return None;
        }
        let keep = match crate::user_commands::messages_to_keep(&request.args) {
            Ok(keep) => keep,
            Err(error) => return Some(Err(error)),
        };
        #[cfg(test)]
        COLD_PREVIEW_READS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let read = self.inner.store.as_ref()?.read_state(key);
        let saved = match crate::store::LoadError::kept(read) {
            Ok(Some(saved)) => saved,
            Ok(None) if personal_setup => return Some(Err(crate::personal::setup_required())),
            Ok(None) => return None,
            // Answered as a chat ck-mc doesn't hold, it would look as if
            // there were nothing to summarize.
            Err(fault) => {
                if personal_setup {
                    return Some(Err(crate::personal::setup_required()));
                }
                let refused = saved_state::Refused::of(&self.inner, key, fault.damaged);
                return Some(Err(refused.command()));
            }
        };
        if personal_setup
            && !saved
                .chat_scope
                .as_ref()
                .is_some_and(|scope| scope.personal)
        {
            return Some(Err(crate::personal::setup_required()));
        }
        // A chat that a move holds closed gets the same refusal as when it
        // is in memory.
        if self.admit(key).is_err() {
            return Some(Err(session_moving_command()));
        }
        #[cfg(test)]
        COLD_PREVIEW_READS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let summaries = match self
            .inner
            .db
            .as_ref()?
            .newest_compartment(&key.harness, &key.session)
        {
            Ok(summaries) => summaries,
            Err(error) => {
                tracing::warn!(
                    session = %key.session,
                    %error,
                    "ck-mc: session: reading the summary count for a cold wrap-up preview failed"
                );
                return None;
            }
        };
        Some(crate::user_commands::preview_value(
            crate::session::wrapup_cold::cold_wrapup_preview(&saved, summaries, keep),
        ))
    }

    /// A command on memories, observations, the dreamer or notes. It runs on
    /// the calling task: each is a few short transactions on `mc.db`,
    /// and its answer is kept in `sessions.db`, not in a session.
    async fn owner_command(
        &self,
        request: crate::user_commands::Request,
        check: crate::user_commands::delete_approval::Check<'_>,
        computer: impl std::future::Future<Output = Option<String>> + Send,
        personal_chat: Option<&SessionRef>,
    ) -> Result<Value, subc_protocol::ErrorBody> {
        use crate::user_commands::{self as commands, owner, Request};
        let (id, subject) = match &request {
            Request::Preview(request) => (&request.id, &request.subject),
            Request::Run(request) => (&request.id, &request.subject),
        };
        if personal_chat.is_none()
            && matches!(id.as_str(), "dreamer_run_now" | commands::dreamer::RUN_ALL)
        {
            if let Some(engine) = self.inner.dreamer.as_ref() {
                self.protect_dreamer_chat_sources(engine);
            }
            if let cortexkit_role_user_commands::Subject::Project { project_id } = subject {
                let personal = self
                    .nightly_personal_projects(now_ms())
                    .await
                    .ok_or_else(|| subc_protocol::ErrorBody::new(
                        "unavailable",
                        "Magic Context could not read which app owns the project's chats. Try again shortly.",
                    ))?
                    .contains(project_id);
                if !crate::personal::way(personal, crate::personal::Work::Nightly).agents() {
                    return Err(subc_protocol::ErrorBody::new(
                        "app_required",
                        "Nightly work must run through the app that owns the chat.",
                    ));
                }
            }
        }
        let leftovers = if id == commands::leftovers::ID {
            let computer = computer.await;
            let project_exists = match subject {
                cortexkit_role_user_commands::Subject::Project { project_id }
                    if computer.is_some() =>
                {
                    crate::app_read::project_removal::leftovers::project_exists(
                        self.inner.client.as_ref(),
                        project_id,
                    )
                    .await
                }
                _ => None,
            };
            Some(commands::leftovers::Access {
                module: self,
                computer,
                project_exists,
            })
        } else {
            None
        };
        let project_known = match subject {
            _ if personal_chat.is_some() => true,
            cortexkit_role_user_commands::Subject::Project { project_id } => {
                self.inner.app_read.knows_project(project_id).await
            }
            _ => true,
        };
        let context = owner::Context {
            db: self.inner.db.as_ref(),
            store: self.inner.store.as_deref(),
            dreamer: if personal_chat.is_some() {
                self.inner.app_dreamer.as_ref()
            } else {
                self.inner.dreamer.as_ref()
            },
            dreamer_settings: if personal_chat.is_some() {
                Some(self.inner.config.personal_manual_dreamer())
            } else {
                self.inner.config.dreamer()
            },
            client: &self.inner.client,
            personal_chat,
            project_known,
            gate: Some(self.inner.journal.gate().as_ref()),
            leftovers,
        };
        match request {
            Request::Preview(request) => {
                let preview = owner::preview(&context, &request)?;
                preview.check().map_err(|e| e.refusal())?;
                serde_json::to_value(preview).map_err(|_| commands::invalid("reply"))
            }
            Request::Run(request) => {
                let reply =
                    owner::run(&context, &request, &self.inner.pending_delete, check).await?;
                reply.check().map_err(|e| e.refusal())?;
                serde_json::to_value(reply).map_err(|_| commands::invalid("reply"))
            }
        }
    }
}
