use super::*;
use crate::store::PersonalNightlyChat;

fn report_damaged_scope(chat: &SessionRef) {
    use std::{collections::HashSet, sync::LazyLock};

    static REPORTED: LazyLock<Mutex<HashSet<SessionRef>>> = LazyLock::new(Mutex::default);
    let first = REPORTED
        .lock()
        .expect("damaged scope reports")
        .insert(chat.clone());
    if first {
        tracing::warn!(
            harness = %chat.harness,
            session = %chat.session,
            "ck-mc: nightly work treats a chat with unreadable saved scope as personal"
        );
    }
}

impl<C: RunnerClient + Router> Module<C> {
    pub(super) fn protect_dreamer_chat_sources(&self, engine: &crate::dreamer::engine::Engine) {
        engine.set_chat_exclusions(Self::chat_source_reader(&self.inner, false));
    }

    pub(super) fn chat_source_reader(
        inner: &Arc<Inner<C>>,
        need_known: bool,
    ) -> mc_db::chat_sources::ReadSources {
        use mc_db::chat_sources::Sources;
        let inner = Arc::downgrade(inner);
        Arc::new(move || {
            let Some(inner) = inner.upgrade() else {
                return Sources::Unreadable;
            };
            let Some(db) = &inner.db else {
                return Sources::Unreadable;
            };
            let Some(chats) = Self::nightly_chats(&inner) else {
                return Sources::Unreadable;
            };
            let Ok(held) =
                db.with_connection(|conn| crate::personal::projects::held_projects(conn))
            else {
                return Sources::Unreadable;
            };
            let mut keys: std::collections::BTreeSet<_> = chats
                .into_keys()
                .map(|chat| (chat.harness, chat.session))
                .collect();
            // Keep the live provenance even if a chat is erased just after
            // an evidence query has read one of its rows.
            keys.extend(
                inner
                    .personal_activity
                    .lock()
                    .expect("personal activity")
                    .keys()
                    .map(|chat| (chat.harness.clone(), chat.session.clone())),
            );
            let sources = Sources::from_chats(Some(keys), !held.is_empty());
            if !need_known || !sources.restricted() {
                return sources;
            }
            let mut known = match &inner.store {
                Some(store) => match store.known_chat_keys() {
                    Ok(known) => known,
                    Err(_) => return Sources::Unreadable,
                },
                None => Default::default(),
            };
            known.extend(
                inner
                    .set_up
                    .lock()
                    .expect("setup sessions")
                    .keys()
                    .map(|chat| (chat.harness.clone(), chat.session.clone())),
            );
            sources.with_known(known)
        })
    }

    pub(super) async fn personal_nightly_chats(
        &self,
    ) -> Option<HashMap<SessionRef, PersonalNightlyChat>> {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || Self::nightly_chats(&inner))
            .await
            .ok()?
    }

    fn nightly_chats(inner: &Inner<C>) -> Option<HashMap<SessionRef, PersonalNightlyChat>> {
        // Copy the open chats first: every Setup and notice needs this lock,
        // and the store read can take a while. A chat is saved before it is
        // closed, so the store has each one that left in between; one that
        // opened in between is seen by the caller's look after its read.
        let setups: Vec<(SessionRef, bool)> = inner
            .set_up
            .lock()
            .expect("setup sessions")
            .iter()
            .map(|(chat, setup)| (chat.clone(), setup.personal))
            .collect();
        let mut chats = match &inner.store {
            Some(store) => store.personal_nightly_chats().ok()?,
            None => HashMap::new(),
        };
        for (chat, scope) in &chats {
            if matches!(scope, PersonalNightlyChat::Damaged) {
                report_damaged_scope(chat);
            }
        }
        let projects = inner.session_projects.lock().expect("session projects");
        let activity = inner.personal_activity.lock().expect("personal activity");
        for (chat, personal) in &setups {
            let saved_at = match chats.get(chat) {
                Some(PersonalNightlyChat::Damaged) => continue,
                Some(PersonalNightlyChat::Identified { at, .. }) => *at,
                None => 0,
            };
            if *personal {
                let project = projects.get(chat);
                let at = activity
                    .get(chat)
                    .copied()
                    .unwrap_or_default()
                    .max(saved_at);
                chats.insert(
                    chat.clone(),
                    PersonalNightlyChat::Identified {
                        project: project.map(|project| project.id.clone()),
                        folder: project.map(|project| project.root.clone()),
                        at,
                    },
                );
            } else {
                chats.remove(chat);
            }
        }
        Some(chats)
    }

    pub(super) async fn personal_dreamer_round(&self, db: &Arc<ContextDb>, now: i64) {
        let (Some(settings), Some(engine)) = (
            self.inner.config.personal_dreamer(),
            &self.inner.app_dreamer,
        ) else {
            return;
        };
        engine.load_app_waits(db);
        let Some(chats) = self.personal_nightly_chats().await else {
            return;
        };
        let Some(projects) = self.nightly_personal_projects_from(&chats, now) else {
            return;
        };
        let cutoff = now.saturating_sub(crate::dreamer::engine::RECENT_CHAT_MS);
        let mut candidates: HashMap<String, (i64, SessionRef, String)> = HashMap::new();
        let allowed = |chat: &SessionRef| {
            self.inner
                .personal_background
                .way(true, &chat.harness, crate::personal::Work::Nightly)
                .available()
        };
        for (chat, scope) in chats {
            let PersonalNightlyChat::Identified {
                project: Some(project),
                folder: Some(folder),
                at,
            } = scope
            else {
                continue;
            };
            if !allowed(&chat)
                || !projects.contains(&project)
                || !settings.runs_for(&project)
                || engine.app_chat_deleted(db, &chat)
            {
                continue;
            }
            let at = db.with_connection(|conn| conn.query_row(
                "SELECT coalesce(max(updated_at),0) FROM session_projects WHERE project_path = ?1 AND harness = ?2 AND session_id = ?3",
                rusqlite::params![project, chat.harness, chat.session], |row| row.get::<_, i64>(0),
            )).map_or(at, |recorded| recorded.max(at));
            // An idle personal project stays out of the managed round too.
            if at < cutoff {
                continue;
            }
            if candidates.get(&project).is_none_or(|(last, prior, _)| {
                (at, &chat.harness, &chat.session) > (*last, &prior.harness, &prior.session)
            }) {
                candidates.insert(project, (at, chat, folder));
            }
        }
        let config = &self.inner.config;
        candidates.retain(|_, (_, _, folder)| config.personal_project_allows_nightly(folder, None));
        if candidates.is_empty()
            || !crate::restore::settle_undone(db, || now)
            || !engine.start(db, now)
        {
            return;
        }
        let mut targets = HashMap::new();
        for (project, (_, chat, folder)) in candidates {
            let profile = self
                .personal_dreamer_profile(&chat, &project, &folder)
                .await;
            self.inner
                .personal_background
                .note_waiting_night(&project, profile.as_ref().err().map(String::as_str));
            if profile.is_ok_and(|profile| {
                engine.learn_personal_project(db, &project, &folder, profile, &settings, now)
            }) {
                targets.insert(project, chat);
            }
        }
        targets.retain(|_, chat| allowed(chat));
        engine.tick_personal(
            db,
            &self.inner.client,
            &settings,
            now,
            &targets,
            |root, kind| config.personal_project_allows_nightly(root, Some(kind)),
        );
    }

    pub(super) async fn personal_dreamer_profile(
        &self,
        chat: &SessionRef,
        project: &str,
        folder: &str,
    ) -> Result<Arc<crate::memory_profile::Profile>, String> {
        use project_packs::Nightly;
        let context = match project_packs::nightly(&self.inner, project, folder, true).await {
            Nightly::Answer(context) => Some(context),
            Nightly::WrongProject => return Err("its folder belongs to another project now".into()),
            Nightly::Unanswered => self
                .inner
                .store
                .as_ref()
                .and_then(|store| store.memory_context(chat))
                .filter(|context| context.project_id.as_deref() == Some(project))
                .map(Box::new),
        };
        if let Some(reason) = crate::memory_categories::pack_state(context.as_deref()).reason {
            return Err(reason.to_owned());
        }
        crate::memory_profile::prompt_profile(context.as_deref())
            .map(Arc::new)
            .map_err(|error| error.detail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed_nightly_chats(
        dir: &std::path::Path,
        db: &ContextDb,
        store: &crate::store::Store,
        now: i64,
    ) {
        let mut project_id = String::new();
        for (harness, chat, age) in [("pi", "older", 100), ("opencode2", "newest", 1)] {
            let route = crate::personal::tests::route(
                dir,
                chat,
                true,
                subc_protocol::scope::ScopeKind::Head,
            );
            let project = route.project.unwrap();
            project_id.clone_from(&project.id);
            let key = SessionRef::new(crate::route::PERSONAL_OWNER, harness, chat);
            store
                .save(
                    &key,
                    &crate::store::Durable {
                        setup_scope: Some(crate::store::SetupScope {
                            project: Some(project.clone()),
                            workdir: Some(project.root),
                            agent_id: None,
                        }),
                        chat_scope: route.chat_scope.as_deref().cloned(),
                        ..Default::default()
                    },
                )
                .unwrap();
            db.with_connection(|conn| conn.execute(
                "INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES (?1,?2,?3,?4)",
                rusqlite::params![chat, harness, project_id, now - age],
            )).unwrap();
        }
        db.with_connection(|conn| {
            for id in 1..=4 {
                let text = format!("Made-up rule {id}.");
                conn.execute("INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,
                            first_seen_at,created_at,updated_at,last_seen_at) VALUES (?1,'project',?2,'swe:project-rules','PROJECT_RULES',?3,?4,0,0,0,0)",
                    rusqlite::params![id, project_id, text, crate::memory_writes::normalized_hash(&text)]).unwrap();
            }
        });
    }

    #[tokio::test]
    async fn nightly_app_work_requires_a_chat_used_in_the_last_fourteen_days() {
        use mc_ports::own_app::test_support::Owner;

        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
        let now = now_ms();
        let cutoff = now - crate::dreamer::engine::RECENT_CHAT_MS;
        seed_nightly_chats(dir.path(), &db, &store, now);
        let owner = Owner::new(|method, _| {
            assert_eq!(method, "personal.task_model");
            Ok(
                serde_json::json!({"result":{"none":{"code":"cost_unknown","message":"no price","retryable":false}}}),
            )
        });
        let config_path = dir.path().join("config.json");
        std::fs::write(
            &config_path,
            r#"{"dreamer":{"enabled":true,"tasks":{"curate":{"schedule":"0 5 * * *"}}}}"#,
        )
        .unwrap();
        let module = Module::new(
            owner,
            Config::Files(crate::config::Loader::with_user_path(config_path)),
            Some(db),
            Some(store),
        );
        let db = module.inner.db.as_ref().unwrap();
        assert_eq!(
            module.nightly_personal_projects(now).await.unwrap().len(),
            1
        );
        Box::pin(module.personal_dreamer_round(db, now)).await;
        db.with_connection(|conn| {
            conn.execute("UPDATE session_projects SET updated_at=?1", [cutoff - 1])
                .unwrap();
            // Only curate is due once both chats have gone idle.
            assert_eq!(
                conn.execute(
                    "UPDATE dream_schedules SET next_due_at=?1 WHERE task='swe:curate'",
                    [now],
                )
                .unwrap(),
                1
            );
        });
        let engine = module.inner.app_dreamer.as_ref().unwrap();
        let round = || async {
            Box::pin(module.personal_dreamer_round(db, now)).await;
            tokio::time::timeout(Duration::from_secs(5), async {
                while !engine.is_idle_for_tests() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            module.inner.client.calls().len()
        };
        assert_eq!(
            round().await,
            0,
            "an idle project asked the app for a model"
        );
        db.with_connection(|conn| {
            conn.execute(
                "UPDATE session_projects SET updated_at=?1 WHERE session_id='newest'",
                [cutoff],
            )
            .unwrap();
        });
        assert_eq!(round().await, 1, "a chat at the cutoff must still qualify");
    }

    #[tokio::test]
    async fn personal_project_veto_leaves_a_due_task_alone_without_blocking_its_peer() {
        use mc_ports::own_app::test_support::Owner;

        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
        let now = now_ms();
        seed_nightly_chats(dir.path(), &db, &store, now);
        let owner = Owner::new(|method, params| {
            assert_eq!(method, "personal.task_model");
            assert_eq!(params["task"], "magic-context.dream.curate");
            Ok(
                serde_json::json!({"result":{"none":{"code":"cost_unknown","message":"no price","retryable":false}}}),
            )
        });
        let user = dir.path().join("user.jsonc");
        std::fs::write(&user, r#"{"dreamer":{"enabled":true}}"#).unwrap();
        let settings = dir.path().join(".cortexkit");
        std::fs::create_dir(&settings).unwrap();
        let project = settings.join("magic-context.jsonc");
        let module = Module::new(
            owner,
            Config::Files(crate::config::Loader::with_user_path(user)),
            Some(db),
            Some(store),
        );
        let db = module.inner.db.as_ref().unwrap();
        Box::pin(module.personal_dreamer_round(db, now)).await;
        db.with_connection(|conn| {
            assert_eq!(conn.execute(
                "UPDATE dream_schedules SET next_due_at=?1 WHERE task IN ('swe:classify-memories','swe:curate')",
                [now],
            ).unwrap(), 2);
        });
        let engine = module.inner.app_dreamer.as_ref().unwrap();
        let round = async || {
            Box::pin(module.personal_dreamer_round(db, now)).await;
            tokio::time::timeout(Duration::from_secs(5), async {
                while !engine.is_idle_for_tests() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        };

        crate::config::test_support::rewrite_config(&project, r#"{"memory":{"enabled":false}}"#, 1);
        round().await;
        assert!(module.inner.client.calls().is_empty());

        crate::config::test_support::rewrite_config(
            &project,
            r#"{"dreamer":{"tasks":{"classify-memories":{"schedule":""}}}}"#,
            2,
        );
        round().await;
        assert_eq!(module.inner.client.calls().len(), 1);
        let blocked: (i64, i64) = db.with_connection(|conn| conn.query_row(
            "SELECT next_due_at,(SELECT count(*) FROM dream_task_runs WHERE task='swe:classify-memories')
                FROM dream_schedules WHERE task='swe:classify-memories'", [], |row| Ok((row.get(0)?, row.get(1)?)),
        )).unwrap();
        assert_eq!(blocked, (now, 0));
    }

    #[tokio::test]
    async fn personal_nightly_opt_in_asks_only_the_last_used_app_once() {
        run_personal_nightly(false).await;
    }

    #[tokio::test]
    async fn personal_nightly_keeps_working_in_the_other_app_after_disconnect() {
        run_personal_nightly(true).await;
    }

    async fn run_personal_nightly(disconnected: bool) {
        use mc_ports::own_app::test_support::Owner;
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
        let now = now_ms();
        seed_nightly_chats(dir.path(), &db, &store, now);
        if disconnected {
            crate::personal::Background::default().test_pause(&db, "opencode2");
        }
        let owner = Owner::new(move |method, params| {
            Ok(match method {
                "personal.task_model" => {
                    assert_eq!(
                        params["chat"],
                        if disconnected { "older" } else { "newest" }
                    );
                    assert_eq!(params["task"], "magic-context.dream.curate");
                    json!({"result":{"choice":{"provider":"test","model":"model","sign_in":"fixture", "context":400_000,"output":4_000,"source":"configured"}}})
                }
                "personal.task_run" => {
                    json!({"result":{"task_id":params["task_id"],"state":"running"}})
                }
                "personal.task_result" => {
                    json!({"result":{"task_id":params["task_id"],"state":"done","text":"<curate></curate>","cut":false}})
                }
                "personal.task_end" => json!({"result":{"ended":true}}),
                other => panic!("unexpected call {other}"),
            })
        });
        let config_path = dir.path().join("config.json");
        std::fs::write(&config_path, "{}").unwrap();
        let module = Module::new(
            owner,
            Config::Files(crate::config::Loader::with_user_path(config_path.clone())),
            Some(db),
            Some(store),
        );
        let db = module.inner.db.as_ref().unwrap();
        module.personal_dreamer_round(db, now).await;
        let count = |sql| {
            db.with_connection(|conn| conn.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap())
        };
        assert_eq!(count("SELECT count(*) FROM dream_schedules"), 0);
        assert!(module.inner.client.calls().is_empty());

        // The file's time decides whether it's read again, and two writes in a
        // row can get the same one.
        crate::config::test_support::rewrite_config(
            &config_path,
            r#"{"dreamer":{"enabled":true,"tasks":{"curate":{"schedule":"0 5 * * *"}}}}"#,
            1,
        );
        module.personal_dreamer_round(db, now).await;
        assert!(count("SELECT count(*) FROM dream_schedules") > 0);
        assert_eq!(
            count("SELECT count(*) FROM dream_schedules WHERE level != 'project'"),
            0
        );
        db.with_connection(|conn| {
            conn.execute(
                "UPDATE dream_schedules SET next_due_at = ?1 WHERE task = 'swe:curate'",
                [now],
            )
            .unwrap()
        });
        module.personal_dreamer_round(db, now).await;
        module.personal_dreamer_round(db, now).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while module
                .inner
                .client
                .calls()
                .last()
                .map(|(method, _)| method.as_str())
                != Some("personal.task_end")
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(count("SELECT count(*) FROM dream_task_runs"), 1);
        let calls = module.inner.client.calls();
        assert_eq!(
            calls
                .iter()
                .map(|(method, _)| method.as_str())
                .collect::<Vec<_>>(),
            [
                "personal.task_model",
                "personal.task_run",
                "personal.task_result",
                "personal.task_end"
            ]
        );
    }

    #[tokio::test]
    async fn personal_guard_nightly_uses_the_next_chat_after_app_deletion() {
        use mc_ports::own_app::test_support::Owner;
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
        let now = now_ms();
        seed_nightly_chats(dir.path(), &db, &store, now);
        let owner = Owner::new(|method, _| {
            assert_eq!(method, "personal.task_model");
            Ok(
                json!({"result":{"none":{"code":"chat_deleted","message":"deleted","retryable":false}}}),
            )
        });
        let config_path = dir.path().join("config.json");
        std::fs::write(
            &config_path,
            r#"{"dreamer":{"enabled":true,"tasks":{"curate":{"schedule":"0 5 * * *"}}}}"#,
        )
        .unwrap();
        let module = Module::new(
            owner,
            Config::Files(crate::config::Loader::with_user_path(config_path)),
            Some(db),
            Some(store),
        );
        let db = module.inner.db.as_ref().unwrap();
        let engine = module.inner.app_dreamer.as_ref().unwrap();
        module.personal_dreamer_round(db, now).await;
        for expected in [
            vec!["newest"],
            vec!["newest", "older"],
            vec!["newest", "older"],
        ] {
            assert_eq!(
                db.with_connection(|conn| conn
                    .execute(
                        "UPDATE dream_schedules SET next_due_at=?1 WHERE task='swe:curate'",
                        [now]
                    )
                    .unwrap()),
                1
            );
            module.personal_dreamer_round(db, now).await;
            tokio::time::timeout(Duration::from_secs(5), async {
                while !engine.is_idle_for_tests() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            let calls = module.inner.client.calls();
            assert_eq!(
                calls
                    .iter()
                    .map(|(_, params)| params["chat"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                expected
            );
            let runs: i64 = db.with_connection(|conn| {
                conn.query_row(
                    "SELECT count(*) FROM dream_task_runs WHERE outcome='cancelled'",
                    [],
                    |row| row.get(0),
                )
                .unwrap()
            });
            assert_eq!(runs as usize, expected.len());
        }
    }

    #[tokio::test]
    async fn a_model_chosen_in_the_settings_starts_the_held_nightly_task_again() {
        Box::pin(rearm_nightly_hold("cost_unknown", &[], Wake::Settings)).await;
    }

    #[tokio::test]
    async fn exhausted_app_models_wait_for_the_next_night_or_a_routing_change() {
        Box::pin(rearm_nightly_hold("tried_out", &[], Wake::Settings)).await;
    }

    #[tokio::test]
    async fn the_owning_apps_setup_releases_exhaustion_without_erasing_the_paid_failure() {
        Box::pin(rearm_nightly_hold("tried_out", &["paid"], Wake::AppSetup)).await;
    }

    #[tokio::test]
    async fn exhaustion_keeps_the_app_retry_timer_but_can_wake_earlier() {
        for wake in [Wake::AppSetup, Wake::Settings] {
            Box::pin(rearm_nightly_hold("tried_out", &["paid", "timed"], wake)).await;
        }
    }

    enum Wake {
        Settings,
        AppSetup,
    }

    async fn rearm_nightly_hold(code: &'static str, prior: &'static [&'static str], wake: Wake) {
        use mc_ports::own_app::test_support::Owner;
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
        let now = now_ms();
        seed_nightly_chats(dir.path(), &db, &store, now);
        let mut sign_in = String::new();
        let owner = Owner::new(move |method, params| {
            Ok(match method {
                "personal.task_model" => {
                    let tried = params["tried"].as_array().unwrap().len();
                    match prior.get(tried) {
                        Some(entry) => {
                            json!({"result":{"choice":{"provider":"test","model":"model",
                            "sign_in":entry,"context":400_000,"output":4_000,"source":"configured"}}})
                        }
                        None => {
                            json!({"result":{"none":{"code":code,"message":"no model","retryable":false}}})
                        }
                    }
                }
                "personal.task_run" => {
                    sign_in = params["entry"]["sign_in"].as_str().unwrap().to_owned();
                    json!({"result":{"task_id":params["task_id"],"state":"running"}})
                }
                "personal.task_result" if sign_in == "paid" => {
                    json!({"result":{"task_id":params["task_id"],"state":"done","text":"not a curate list",
                        "cut":false,"usage":{"input":123,"output":4}}})
                }
                "personal.task_result" if sign_in == "timed" => {
                    json!({"result":{"task_id":params["task_id"],"state":"failed","started":"no",
                        "code":"limit","message":"retry after the quota resets","retry_after_ms":90_000}})
                }
                "personal.task_end" => json!({"result":{"ended":true}}),
                other => panic!("unexpected call {other}"),
            })
        });
        let config_path = dir.path().join("config.json");
        std::fs::write(
            &config_path,
            r#"{"dreamer":{"enabled":true,"tasks":{"curate":{"schedule":"0 5 * * *"}}}}"#,
        )
        .unwrap();
        let module = Module::new(
            owner,
            Config::Files(crate::config::Loader::with_user_path(config_path)),
            Some(db),
            Some(store),
        );
        let db = module.inner.db.as_ref().unwrap();
        let engine = module.inner.app_dreamer.as_ref().unwrap();
        let next_due = || {
            db.with_connection(|conn| {
                conn.query_row(
                    "SELECT next_due_at FROM dream_schedules WHERE task='swe:curate'",
                    [],
                    |row| row.get::<_, Option<i64>>(0),
                )
                .unwrap()
            })
        };
        let round = || async {
            Box::pin(module.personal_dreamer_round(db, now_ms())).await;
            tokio::time::timeout(Duration::from_secs(5), async {
                while !engine.is_idle_for_tests() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            module
                .inner
                .client
                .calls()
                .iter()
                .filter(|(method, _)| method == "personal.task_model")
                .count()
        };
        round().await;
        db.with_connection(|conn| {
            conn.execute(
                "UPDATE dream_schedules SET next_due_at=?1 WHERE task='swe:curate'",
                [now],
            )
            .unwrap()
        });
        let selects = prior.len() + 1;
        assert_eq!(round().await, selects);
        let due = next_due();
        let (status, error, input): (String, String, i64) = db.with_connection(|conn| {
            conn.query_row(
                "SELECT s.last_status, s.last_error, r.input_tokens FROM dream_schedules s
                 JOIN dream_task_runs r ON r.owner_id=s.owner_id AND r.task=s.task
                 WHERE s.task='swe:curate' ORDER BY r.id DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap()
        });
        assert_eq!(status, "waiting");
        if prior.contains(&"timed") {
            assert!(error.starts_with("limit:"), "{error}");
            assert!((now_ms()..=now_ms() + 90_000).contains(&due.unwrap()));
        } else {
            assert!(error.starts_with(code), "{error}");
            // A missing setting waits until somebody changes it. A night
            // without a result is only over: the next one tries again.
            let next_night = mc_base::cron::next_due("0 5 * * *", now_ms());
            assert_eq!(due, next_night.filter(|_| code == "tried_out"));
        }
        if prior.contains(&"paid") {
            assert!(
                error.contains("curate list missing complete root element"),
                "{error}"
            );
            assert_eq!(input, 123);
        }
        assert_eq!(round().await, selects);

        match wake {
            Wake::Settings => module.routing_changed(now_ms()),
            Wake::AppSetup => {
                engine.app_activity(db, "pi", true, now_ms());
                engine.app_activity(db, "opencode2", false, now_ms());
                assert_eq!(next_due(), due);
                engine.app_activity(db, "opencode2", true, now_ms());
            }
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            while next_due() == due {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(round().await, 2 * selects);
        assert_eq!(round().await, 2 * selects);
    }
}
