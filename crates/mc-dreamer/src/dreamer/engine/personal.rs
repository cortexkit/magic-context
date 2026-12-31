use super::*;
use cortexkit_role_compaction::read::SessionRef;
use mc_ports::own_app::{OwnApp, Target};

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct ScheduleSeed {
    profile: String,
    pub(super) definitions: Vec<(String, String)>,
}

impl Engine {
    pub(super) fn personal_seed(
        &self,
        profile: &Profile,
        settings: &Settings,
    ) -> Option<ScheduleSeed> {
        self.project_only.then(|| ScheduleSeed {
            profile: profile.digest.clone(),
            definitions: self.personal_definitions(profile, settings),
        })
    }
    pub fn remember_personal_project(
        &self,
        project: &str,
        root: &str,
        profile: Arc<Profile>,
        settings: &Settings,
    ) {
        debug_assert!(self.project_only);
        self.projects.lock().expect("dreamer projects").insert(
            project.to_owned(),
            Project {
                root: root.to_owned(),
                profile,
                settings: settings.clone(),
            },
        );
    }

    pub(super) fn personal_definitions(
        &self,
        profile: &Profile,
        settings: &Settings,
    ) -> Vec<(String, String)> {
        let mut definitions: Vec<_> = self
            .declarations(profile)
            .into_iter()
            .filter_map(|task| {
                Some((
                    task["id"].as_str()?.to_owned(),
                    schedule(settings, task["kind"].as_str()?),
                ))
            })
            .collect();
        definitions.sort_unstable();
        definitions
    }

    pub(super) fn seed_definitions(
        conn: &rusqlite::Connection,
        owner: &OwnerKey,
        definitions: &[(String, String)],
        now: i64,
    ) -> rusqlite::Result<()> {
        for (task, schedule) in definitions {
            store::ensure_schedule(conn, owner, task, schedule, now)?;
        }
        Ok(())
    }

    pub fn learn_personal_project(
        &self,
        db: &ContextDb,
        project: &str,
        root: &str,
        profile: Arc<Profile>,
        settings: &Settings,
        now: i64,
    ) -> bool {
        let owner = OwnerKey::project(project);
        if db
            .with_connection(|conn| {
                Self::seed_definitions(
                    conn,
                    &owner,
                    &self.personal_definitions(&profile, settings),
                    now,
                )
            })
            .is_err()
        {
            return false;
        }
        self.remember_personal_project(project, root, profile, settings);
        true
    }

    pub fn personal_tools_task(kind: &str) -> bool {
        kind == keeper::KIND || demand(kind).is_some_and(|demand| demand.reads_code)
    }
    pub fn app_closed_waiting(&self, harness: &str) -> bool {
        self.closed_apps_waiting
            .lock()
            .expect("closed app waits")
            .contains(harness)
    }

    /// A notice can be the first report after a process restart as well as
    /// after a broken connection. Reload saved closed-app holds once, not on each notice.
    pub fn load_app_waits(&self, db: &ContextDb) {
        if self.app_holds_loaded.get().is_none() {
            let mut closed = self.closed_apps_waiting.lock().expect("closed app waits");
            if self.app_holds_loaded.get().is_none() {
                if let Ok(saved) = db.with_connection(|conn| store::closed_app_holds(conn)) {
                    closed.extend(saved);
                    let _ = self.app_holds_loaded.set(());
                }
            }
        }
    }
    /// Project-only scheduling shares startup recovery and reservations with
    /// the managed round. It keeps separate project records so those projects
    /// cannot carry global or workspace work or be selected by the agent round.
    ///
    /// The managed engine's settings sources are not copied: they answer from
    /// settings that hold for agents. The caller gives this engine its own
    /// ([`Self::with_embedding`], [`Self::with_mural_enabled`]), or tasks that
    /// need them have nothing to do.
    pub fn for_personal_projects(&self) -> Self {
        let mut engine = Self::with_holder(self.holder.clone(), Vec::new());
        engine.tasks = self.tasks.clone();
        engine.recovery = self.recovery.clone();
        engine.running = self.running.clone();
        engine.clock = self.clock.clone();
        engine.project_only = true;
        engine
    }

    /// The embedding provider a run of `owner` plans with, naming who pays.
    pub(super) fn run_embedding(&self, owner: &Owner) -> Option<crate::embedding::Provider> {
        let (Owner::Project { root, id }, Some(source)) = (owner, &self.embedding) else {
            return None;
        };
        source(root).map(|mut provider| {
            // In a person's own project the provider already names the person
            // as the payer; no project's limit covers it.
            if !self.project_only {
                provider.set_spend_project(Some(id));
            }
            provider
        })
    }

    /// Dispatch only project schedules with a currently selected app chat.
    /// The managed tick alone handles keeper lists, workspace scheduling,
    /// tasks that run once rather than on a schedule, and refused packs.
    pub fn tick_personal<C: RunnerClient + Router>(
        self: &Arc<Self>,
        db: &Arc<ContextDb>,
        client: &Arc<C>,
        settings: &Settings,
        now: i64,
        targets: &HashMap<String, SessionRef>,
        allows: impl Fn(&str, &str) -> bool,
    ) {
        debug_assert!(self.project_only);
        if targets.is_empty() || !self.start(db, now) {
            return;
        }
        let Ok(due) = db.with_connection(|conn| store::due(conn, now)) else {
            return;
        };
        for due in due {
            let project = &due.owner.owner_id;
            if due.owner.level != "project" || !settings.runs_for(project) {
                continue;
            }
            let Some(chat) = targets
                .get(project)
                .filter(|chat| !self.app_chat_deleted(db, chat))
            else {
                continue;
            };
            let Some(seen) = self
                .projects
                .lock()
                .expect("dreamer projects")
                .get(project)
                .cloned()
            else {
                continue;
            };
            let Some(kind) = self
                .declarations(&seen.profile)
                .into_iter()
                .find_map(|task| {
                    (task["id"].as_str() == Some(due.task.as_str()))
                        .then(|| task["kind"].as_str())
                        .flatten()
                })
            else {
                continue;
            };
            // A local veto leaves the person's schedule intact and does not
            // claim the project ahead of another due task.
            if !allows(&seen.root, kind) || !self.claim(std::slice::from_ref(&due.owner), &due.task)
            {
                continue;
            }
            let engine = self.clone();
            let (db, settings) = (db.clone(), settings.clone());
            let app = OwnApp::new(
                client.clone(),
                Target::Chat(chat.clone()),
                crate::routing::dream_consumer(kind),
            );
            self.spawn(async move {
                let owner = due.owner.clone();
                let run = engine.run_due(
                    &db,
                    &app,
                    &settings,
                    due,
                    &owner.owner_id,
                    &seen.root,
                    &seen.profile,
                    DueStart::Scheduled,
                );
                crate::job_panic::caught(RUN_JOB, &owner.owner_id, run).await;
                app.finish_work().await;
                engine.release(std::slice::from_ref(&owner));
            });
        }
    }

    pub fn app_activity(&self, db: &ContextDb, harness: &str, setup: bool, now: i64) {
        let closed = self
            .closed_apps_waiting
            .lock()
            .expect("closed app waits")
            .remove(harness);
        if !setup && !closed {
            return;
        }
        if db
            .with_connection(|conn| store::rearm_own_app_waits(conn, harness, setup, now))
            .is_err()
            && closed
        {
            self.closed_apps_waiting
                .lock()
                .expect("closed app waits")
                .insert(harness.to_owned());
        }
    }

    /// Routing's settings changed. Its event isn't stored, so one that gets
    /// lost leaves the hold to the app's next Setup.
    pub fn app_settings_changed(&self, db: &ContextDb, now: i64) {
        if let Err(error) = db.with_connection(|conn| store::rearm_settings_waits(conn, now)) {
            tracing::warn!(%error, "ck-mc: dreamer: tasks that wait for a changed setting stay held");
        }
    }

    pub fn app_chat_deleted(&self, db: &ContextDb, chat: &SessionRef) -> bool {
        self.deleted_app_chats
            .lock()
            .expect("deleted app chats")
            .contains(chat)
            || db
                .with_connection(|conn| store::app_chat_deleted(conn, chat))
                .unwrap_or(true)
    }

    pub fn record_app_deletion(&self, db: &ContextDb, chat: &SessionRef) {
        self.deleted_app_chats
            .lock()
            .expect("deleted app chats")
            .insert(chat.clone());
        let _ = db.with_connection(|conn| store::record_app_deletion(conn, chat));
    }
}

pub(super) fn has_schedules(
    conn: &rusqlite::Connection,
    owner: &OwnerKey,
) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM dream_schedules WHERE level = ?1 AND owner_id = ?2)",
        rusqlite::params![owner.level, owner.owner_id],
        |row| row.get(0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use mc_ports::spend::Owner as Payer;

    /// An agents' run books its embeddings to the project, whose limit covers
    /// them. In a person's own project the payer the source named stays.
    #[test]
    fn only_a_managed_run_books_its_embeddings_to_the_project() {
        let source: EmbeddingSource = Arc::new(|_| {
            crate::embedding::Provider::from_tiers(
                &serde_json::json!({"embedding": {"provider": "openai-compatible",
                    "endpoint": "https://example.com/v1", "model": "made-up"}}),
                &serde_json::json!({}),
                std::path::Path::new("magic-context.jsonc"),
            )
        });
        let owner = Owner::Project {
            id: "pj-one".into(),
            root: "/made-up".into(),
        };
        let managed = Engine::new("this", Vec::new()).with_embedding(source.clone());
        let own = managed.for_personal_projects().with_embedding(source);
        let payer = |engine: &Engine| {
            let provider = engine.run_embedding(&owner).unwrap();
            provider.spend_owner().unwrap().clone()
        };
        assert_eq!(payer(&managed), Payer::new(Some("pj-one"), None));
        assert_eq!(payer(&own), Payer::default());
        assert!(own.run_embedding(&Owner::Global).is_none());
    }
}
