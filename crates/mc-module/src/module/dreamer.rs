//! The dreamer: scheduled rounds, project pack learning, and test accessors.

use super::*;
use crate::store::PersonalNightlyChat;

impl<C: RunnerClient + Router + Send + Sync + 'static> Module<C> {
    /// Run the dreamer once a minute, the first time after upkeep's quiet
    /// period. Each round learns projects from chats and the registry, reads
    /// the packs it needs, and starts the tasks that are due. The person's
    /// `dreamer.disable` stops new runs from the next round.
    pub async fn spawn_dreamer(
        &self,
        runtime: &tokio::runtime::Handle,
    ) -> Result<(), tokio::task::JoinError> {
        let (Some(db), Some(engine)) = (self.inner.db.clone(), self.inner.dreamer.clone()) else {
            return Ok(());
        };
        engine.bind_runtime(runtime);
        if let Some(personal) = &self.inner.app_dreamer {
            personal.bind_runtime(runtime);
            if self.inner.config.personal_dreamer().is_some() {
                personal.load_app_waits(&db);
            }
        }
        let (start_engine, start_db) = (engine.clone(), db.clone());
        // Recover interrupted runs before any request can start another one.
        engine
            .spawn(async move { start_engine.start(&start_db, now_ms()) })
            .await?;
        let module = self.clone();
        let round_engine = engine.clone();
        engine.spawn(async move {
            let engine = round_engine;
            tokio::time::sleep(crate::upkeep::BOOT_QUIET).await;
            loop {
                let settings = module.inner.config.dreamer();
                module
                    .inner
                    .dreamer_enabled
                    .store(settings.is_some(), Ordering::Relaxed);
                let now = now_ms();
                if let Some(settings) = settings {
                    module.dreamer_round(&db, &engine, &settings, now).await;
                } else {
                    engine.start(&db, now);
                }
                module.personal_dreamer_round(&db, now).await;
                // Unsent proposal notices are retried every round, also
                // after the person switched the dreamer off.
                if let Some(notices) = module.inner.docs_notices.get() {
                    notices.publish(&db, module.inner.client.as_ref()).await;
                }
                // So are unsent attribution facts' events: the wake after a
                // fact's commit finds the bus down, or a fact was stored
                // before a restart.
                if let Some(events) = module.inner.attribution_events.get() {
                    events.publish(&db).await;
                }
                tokio::time::sleep(crate::dreamer::engine::TICK).await;
            }
        });
        Ok(())
    }

    pub(crate) async fn dreamer_round(
        &self,
        db: &Arc<ContextDb>,
        engine: &Arc<crate::dreamer::engine::Engine>,
        settings: &crate::dreamer::engine::Settings,
        now: i64,
    ) -> bool {
        // After undo, the old schedules may still name nights already worked.
        // Don't let the engine claim them until the adjusted schedule is saved.
        if !crate::restore::settle_undone(db, || now) || !engine.start(db, now) {
            return false;
        }
        let Some(personal) = self.nightly_personal_projects(now).await else {
            return false;
        };
        let filtered;
        let settings = if personal.is_empty() {
            settings
        } else {
            filtered = {
                let mut settings = settings.clone();
                settings
                    .excluded_projects
                    .extend(personal.into_iter().filter(|_| {
                        !crate::personal::way(true, crate::personal::Work::Nightly).agents()
                    }));
                settings
            };
            &filtered
        };
        let checked = self.learn_dreamer_projects(db, engine, settings, now).await;
        self.protect_dreamer_chat_sources(engine);
        engine.tick_checked(db, &self.inner.client, settings, now, Some(&checked));
        true
    }

    pub(crate) fn personal_projects(&self) -> std::collections::BTreeSet<String> {
        let mut personal = self
            .inner
            .db
            .as_ref()
            .and_then(|db| {
                db.with_connection(|conn| crate::personal::projects::held_projects(conn))
                    .ok()
            })
            .unwrap_or_default();
        let setups = self.inner.set_up.lock().expect("setup sessions");
        let projects = self
            .inner
            .session_projects
            .lock()
            .expect("session projects");
        for (chat, project) in &*projects {
            if setups.get(chat).is_some_and(|setup| setup.personal) {
                personal.insert(project.id.clone());
            }
        }
        for (chat, project) in &*projects {
            if setups.get(chat).is_some_and(|setup| !setup.personal) {
                personal.remove(&project.id);
            }
        }
        personal
    }

    pub(crate) async fn nightly_personal_projects(
        &self,
        now: i64,
    ) -> Option<std::collections::BTreeSet<String>> {
        let chats = self.personal_nightly_chats().await?;
        self.nightly_personal_projects_from(&chats, now)
    }

    pub(super) fn nightly_personal_projects_from(
        &self,
        personal: &HashMap<SessionRef, PersonalNightlyChat>,
        now: i64,
    ) -> Option<std::collections::BTreeSet<String>> {
        use rusqlite::OptionalExtension;

        let scoped_projects = || {
            personal.values().filter_map(|chat| match chat {
                PersonalNightlyChat::Identified { project, .. } => project.clone(),
                PersonalNightlyChat::Damaged => None,
            })
        };
        let Some(db) = &self.inner.db else {
            return Some(scoped_projects().collect());
        };
        db.with_connection(|conn| -> rusqlite::Result<_> {
            let mut held = crate::personal::projects::held_projects(conn)?;
            held.extend(scoped_projects());
            // A chat whose saved scope is damaged counts as personal. Its texts
            // stay out of every night, so another chat may still show that the
            // project is managed.
            for (chat, scope) in personal {
                if matches!(scope, PersonalNightlyChat::Damaged) {
                    let project: Option<String> = conn
                        .prepare_cached(
                            "SELECT project_path FROM session_projects
                              WHERE harness = ?1 AND session_id = ?2",
                        )?
                        .query_row(rusqlite::params![chat.harness, chat.session], |row| {
                            row.get(0)
                        })
                        .optional()?;
                    held.extend(project);
                }
            }
            let keys = personal
                .keys()
                .map(|key| (key.harness.as_str(), key.session.as_str()))
                .collect();
            let cutoff = now.saturating_sub(crate::dreamer::engine::RECENT_CHAT_MS);
            let managed = crate::personal::projects::recently_managed(conn, &held, &keys, cutoff)?;
            held.retain(|project| !managed.contains(project));

            Ok(held)
        })
        .ok()
    }

    pub(super) async fn learn_dreamer_projects(
        &self,
        db: &ContextDb,
        engine: &crate::dreamer::engine::Engine,
        settings: &crate::dreamer::engine::Settings,
        now: i64,
    ) -> std::collections::BTreeSet<String> {
        engine
            .refresh_registry_roots(self.inner.client.as_ref())
            .await;
        engine.retain_projects(settings);
        let mut due = match engine.due_packs(db, settings, now) {
            Ok(due) => due,
            Err(error) => {
                tracing::warn!(%error, "ck-mc: dreamer: reading due tasks failed");
                return Default::default();
            }
        };
        let registry = engine.registered_roots();
        let candidates = if let Some(registry) = &registry {
            let folders = self.inner.dreamer_folders.lock().expect("dreamer folders");
            // A successful pack read does not turn a registry folder into a
            // chat folder. Refresh its choice even after recent use ages out.
            std::mem::take(&mut due.recently_used)
                .into_iter()
                .filter(|project| !folders.learned.contains_key(project))
                .chain(
                    folders
                        .learned
                        .iter()
                        .filter(|(project, folder)| {
                            folder.from_registry
                                && !registry.for_project(project).contains(&folder.root)
                        })
                        .map(|(project, _)| project.clone()),
                )
                .filter(|project| settings.runs_for(project))
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        // Choosing either kind of folder can run git, so do both off the async threads.
        let module = self.clone();
        let roots = registry.clone();
        let (chats, registered) = tokio::task::spawn_blocking(move || {
            let chats = module.pack_folders_for_sessions();
            let mut registered = Vec::new();
            if let Some(roots) = roots {
                let chat_projects: std::collections::BTreeSet<_> =
                    chats.iter().map(|(project, _)| project).collect();
                for project in candidates {
                    if chat_projects.contains(&project) {
                        continue;
                    }
                    if let Some(root) = crate::dreamer::branches::registered_project_folder(
                        roots.for_project(&project),
                    ) {
                        registered.push((project, root));
                    } else {
                        tracing::debug!(%project, "ck-mc: dreamer: no approved project folder exists for learning without a chat");
                    }
                }
            }
            (chats, registered)
        })
        .await
        .expect("finding the dreamer's pack lookup folders");
        let projects: Vec<_> = {
            let mut folders = self.inner.dreamer_folders.lock().expect("dreamer folders");
            folders
                .learned
                .retain(|project, _| settings.runs_for(project));
            for (project, root) in chats
                .into_iter()
                .filter(|(project, _)| settings.runs_for(project))
            {
                if folders.forgotten.get(&project) == Some(&root) {
                    continue;
                }
                if folders
                    .learned
                    .get(&project)
                    .is_none_or(|old| old.root != root || old.from_registry)
                {
                    folders
                        .learned
                        .insert(project, DreamerFolder::new(root, false));
                }
            }
            for (project, root) in registered {
                if folders.forgotten.get(&project) != Some(&root) {
                    folders
                        .learned
                        .insert(project, DreamerFolder::new(root, true));
                }
            }
            folders
                .learned
                .iter()
                .filter(|(project, folder)| {
                    (!folder.from_registry
                        || registry
                            .as_ref()
                            .map_or(!folder.awaiting_registry_pack, |roots| {
                                roots.for_project(project).contains(&folder.root)
                            }))
                        && (!folder.tried
                            || (!folder.usable && !due.scheduled.contains(*project))
                            || due.projects.contains(*project))
                })
                .map(|(project, folder)| {
                    (
                        project.clone(),
                        folder.root.clone(),
                        folder.awaiting_registry_pack,
                    )
                })
                .collect()
        };
        let mut checked = std::collections::BTreeSet::new();
        for (project, root, awaiting_registry_pack) in projects {
            let answer = project_packs::nightly(&self.inner, &project, &root, false).await;
            let wrong = matches!(&answer, project_packs::Nightly::WrongProject);
            let answered = matches!(&answer, project_packs::Nightly::Answer(_));
            let usable = match answer {
                project_packs::Nightly::Answer(context) => {
                    engine.see_project_context(db, &project, &root, Some(&context), settings, now);
                    engine.see_workspace(&project, context.workspace_id.as_deref());
                    checked.insert(project.clone());
                    crate::memory_categories::pack_state(Some(&context))
                        .reason
                        .is_none()
                }
                // Until registry discovery verifies the project's identity, a
                // failed lookup is not a pack refusal. A refusal would advance
                // a due slot without ever establishing a project to run it.
                _ if awaiting_registry_pack => false,
                project_packs::Nightly::WrongProject | project_packs::Nightly::Unanswered => {
                    engine.see_workspace(&project, None);
                    engine.see_refused_project(
                        &project,
                        "Entorhinal did not answer for the project's memory pack",
                    );
                    false
                }
            };
            let mut folders = self.inner.dreamer_folders.lock().expect("dreamer folders");
            let Some(folder) = folders
                .learned
                .get_mut(&project)
                .filter(|folder| folder.root == root)
            else {
                continue;
            };
            folder.tried = true;
            folder.awaiting_registry_pack &= !answered;
            folder.usable = usable;
            folder.mismatches = if wrong { folder.mismatches + 1 } else { 0 };
            if folder.mismatches == 3 {
                folders.learned.remove(&project);
                folders.forgotten.insert(project.clone(), root);
                drop(folders);
                engine.forget_pack_folder(&project);
            }
        }
        checked
    }

    /// Each project with a session set up in this process, with a folder to
    /// look up its memory pack and workspace and host tasks that read no code.
    /// Prefer a main checkout to a chat's temporary worktree. This folder does
    /// not authorize any task to read a checkout.
    pub(super) fn pack_folders_for_sessions(&self) -> Vec<(String, String)> {
        let setups = self.inner.set_up.lock().expect("setup sessions");
        let mut projects: std::collections::BTreeMap<String, Vec<(SessionRef, String)>> =
            std::collections::BTreeMap::new();
        for (session, project) in self
            .inner
            .session_projects
            .lock()
            .expect("session projects")
            .iter()
        {
            if setups.get(session).is_some_and(|setup| setup.personal) {
                continue;
            }
            projects
                .entry(project.id.clone())
                .or_default()
                .push((session.clone(), project.root.clone()));
        }
        projects
            .into_iter()
            .filter_map(|(id, mut sessions)| {
                sessions.sort_by(|(a, _), (b, _)| {
                    (&a.runner, &a.harness, &a.session).cmp(&(&b.runner, &b.harness, &b.session))
                });
                let mut roots: Vec<String> = Vec::new();
                for (_, root) in &sessions {
                    if !roots.contains(root) {
                        roots.push(root.clone());
                    }
                }
                crate::dreamer::branches::project_folder(&roots).map(|folder| (id, folder))
            })
            .collect()
    }

    /// The module's dreamer, for tests that show it a project.
    #[cfg(test)]
    pub(crate) fn dreamer_engine(&self) -> Option<&Arc<crate::dreamer::engine::Engine>> {
        self.inner.dreamer.as_ref()
    }
}

impl DreamerFolder {
    fn new(root: String, from_registry: bool) -> Self {
        Self {
            root,
            from_registry,
            awaiting_registry_pack: from_registry,
            tried: false,
            usable: false,
            mismatches: 0,
        }
    }
}
