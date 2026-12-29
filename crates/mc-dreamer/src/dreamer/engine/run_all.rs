use std::collections::BTreeMap;

use super::*;

/// What a preview saw on disk and which project tasks the pack can run.
#[derive(Debug, PartialEq)]
pub struct RunAll {
    pub state: Value,
    /// (Schedule id, task kind) in schedule order.
    pub tasks: Vec<(String, String)>,
    /// Interrupted runs by schedule id. Their due slots and spend carry over.
    pub restarts: BTreeMap<String, i64>,
    pub seed: Option<ScheduleSeed>,
}

impl Engine {
    pub fn run_all_check(
        &self,
        db: &ContextDb,
        settings: &Settings,
        project: &str,
        now: i64,
    ) -> Result<RunAll, RunNowRefused> {
        // The maintenance startup owns recovery. Preview never opens a write
        // transaction or asks a runner whether any task has work.
        if !self.project_only && !self.recovery.lock().expect("dreamer recovery").ready {
            return Err(RunNowRefused::Recovering);
        }
        let owner = OwnerKey::project(project);
        if !settings.runs_for(project) || self.carrier_refused(&owner, project).is_some() {
            return Err(RunNowRefused::NotSeen);
        }
        let profile = self
            .projects
            .lock()
            .expect("dreamer projects")
            .get(project)
            .map(|seen| seen.profile.clone())
            .ok_or(RunNowRefused::NotSeen)?;
        let state = db
            .with_connection(|conn| store::manual_run_state(conn, &owner, now))
            .map_err(store_refused)?;
        if state["held"] == true
            || self
                .running
                .lock()
                .expect("dreamer runs")
                .contains_key(&owner)
        {
            return Err(RunNowRefused::Locked);
        }
        let seed = if state["schedules"].as_array().is_some_and(Vec::is_empty) {
            self.personal_seed(&profile, settings)
        } else {
            None
        };
        let mut tasks: Vec<_> = self
            .declarations(&profile)
            .into_iter()
            .filter(|declaration| {
                !self.is_global(declaration)
                    && !self.is_workspace(declaration)
                    && !self.is_once(declaration)
            })
            .filter_map(|declaration| {
                let id = declaration["id"].as_str()?;
                let kind = declaration["kind"].as_str()?;
                if schedule(settings, kind).trim().is_empty() {
                    return None;
                }
                if kind == keeper::KIND && !self.keeper_listed(project, settings) {
                    return None;
                }
                let on = seed.is_some()
                    || state["schedules"].as_array()?.iter().any(|row| {
                        row[0] == id && row[1].as_str().is_some_and(|cron| !cron.trim().is_empty())
                    });
                on.then(|| (id.to_owned(), kind.to_owned()))
            })
            .collect();
        tasks.sort_unstable();
        if tasks.is_empty() {
            return Err(RunNowRefused::NotScheduled);
        }
        let restarts = if self.project_only {
            // A question that may have reached the person's app is never
            // continued; its slot moved on when the module started.
            BTreeMap::new()
        } else {
            db.with_connection(|conn| {
                let mut restarts = BTreeMap::new();
                for (task, kind) in &tasks {
                    if let Some(slot) = store::schedule_of(conn, &owner, task)? {
                        if let Some(prior) = restart::pending_retry(conn, &slot, kind)? {
                            restarts.insert(task.clone(), prior);
                        }
                    }
                }
                Ok::<_, rusqlite::Error>(restarts)
            })
            .map_err(store_refused)?
        };
        Ok(RunAll {
            state,
            tasks,
            restarts,
            seed,
        })
    }

    pub fn run_all<C: RunnerClient + Router + Send + Sync + 'static>(
        self: &Arc<Self>,
        db: &Arc<ContextDb>,
        client: &Arc<C>,
        settings: &Settings,
        project: &str,
        approved: &RunAll,
    ) -> Result<(), RunNowRefused> {
        self.run_all_selected(db, client, settings, project, approved, None)
    }

    pub fn run_all_on_app<C: RunnerClient + Router>(
        self: &Arc<Self>,
        db: &Arc<ContextDb>,
        client: &Arc<C>,
        settings: &Settings,
        project: &str,
        approved: &RunAll,
        chat: &cortexkit_role_compaction::read::SessionRef,
    ) -> Result<(), RunNowRefused> {
        self.run_all_selected(db, client, settings, project, approved, Some(chat.clone()))
    }

    fn run_all_selected<C: RunnerClient + Router>(
        self: &Arc<Self>,
        db: &Arc<ContextDb>,
        client: &Arc<C>,
        settings: &Settings,
        project: &str,
        approved: &RunAll,
        chat: Option<cortexkit_role_compaction::read::SessionRef>,
    ) -> Result<(), RunNowRefused> {
        let now = now_ms();
        if self.project_only && !self.start(db, now) {
            return Err(RunNowRefused::Recovering);
        }
        let checked = self.run_all_check(db, settings, project, now)?;
        if &checked != approved {
            return Err(RunNowRefused::SlotChanged);
        }
        let (root, profile) = self
            .projects
            .lock()
            .expect("dreamer projects")
            .get(project)
            .map(|seen| (seen.root.clone(), seen.profile.clone()))
            .ok_or(RunNowRefused::NotSeen)?;
        let owner = OwnerKey::project(project);
        if !self.claim(std::slice::from_ref(&owner), &approved.tasks[0].0) {
            return Err(RunNowRefused::Locked);
        }
        let scheduled = db.with_connection(|conn| make_due(conn, &owner, approved, now));
        let due = match scheduled {
            Ok(Ok(due)) => due,
            failure => {
                self.release(std::slice::from_ref(&owner));
                return Err(match failure {
                    Ok(Err(refusal)) => refusal,
                    Err(error) => store_refused(error),
                    Ok(Ok(_)) => unreachable!(),
                });
            }
        };
        tell(db, &owner);
        let restarts = approved.restarts.clone();
        let (engine, db, client, settings) =
            (self.clone(), db.clone(), client.clone(), settings.clone());
        let kinds = approved.tasks.clone();
        self.spawn(async move {
            for (due, (_, kind)) in due.into_iter().zip(kinds) {
                // Keep the reservation across the list so the timer cannot
                // start a second project task. Each still takes its own lease
                // and lock and settles the now-due slot as usual.
                engine
                    .running
                    .lock()
                    .expect("dreamer runs")
                    .insert(owner.clone(), due.task.clone());
                if let Some(chat) = &chat {
                    let app = mc_ports::own_app::OwnApp::new(
                        client.clone(),
                        mc_ports::own_app::Target::Chat(chat.clone()),
                        crate::routing::dream_consumer(&kind),
                    );
                    let run = engine.run_due(
                        &db,
                        &app,
                        &settings,
                        due,
                        &owner.owner_id,
                        &root,
                        &profile,
                        DueStart::RunAll { restart: None },
                    );
                    crate::job_panic::caught(RUN_JOB, &owner.owner_id, run).await;
                    app.finish_work().await;
                    if app.chat_deleted() {
                        break;
                    }
                } else {
                    let restart = restarts.get(&due.task).copied();
                    let run = engine.run_due(
                        &db,
                        &*client,
                        &settings,
                        due,
                        &owner.owner_id,
                        &root,
                        &profile,
                        DueStart::RunAll { restart },
                    );
                    crate::job_panic::caught(RUN_JOB, &owner.owner_id, run).await;
                }
            }
            engine.release(std::slice::from_ref(&owner));
        });
        Ok(())
    }
}

fn store_refused(error: rusqlite::Error) -> RunNowRefused {
    RunNowRefused::Store(error.to_string())
}

fn make_due(
    conn: &rusqlite::Connection,
    owner: &OwnerKey,
    approved: &RunAll,
    now: i64,
) -> Result<Result<Vec<store::Due>, RunNowRefused>, rusqlite::Error> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let state = store::manual_run_state(&tx, owner, now)?;
    if state["held"] == true {
        return Ok(Err(RunNowRefused::Locked));
    }
    if state != approved.state {
        return Ok(Err(RunNowRefused::SlotChanged));
    }
    if let Some(seed) = &approved.seed {
        Engine::seed_definitions(&tx, owner, &seed.definitions, now)?;
    }
    let mut due = Vec::new();
    for (task, kind) in &approved.tasks {
        let Some(slot) = store::schedule_of(&tx, owner, task)? else {
            return Ok(Err(RunNowRefused::SlotChanged));
        };
        let pending = restart::pending_retry(&tx, &slot, kind)?;
        if pending != approved.restarts.get(task).copied() {
            return Ok(Err(RunNowRefused::SlotChanged));
        }
        // The retry journal points at the existing due time. Changing it
        // would make this run spend from a fresh budget.
        if pending.is_some() {
            due.push(slot);
            continue;
        }
        if !store::due_at(&tx, owner, task, now)? {
            return Ok(Err(RunNowRefused::SlotChanged));
        }
        let Some(slot) = store::schedule_of(&tx, owner, task)? else {
            return Ok(Err(RunNowRefused::SlotChanged));
        };
        due.push(slot);
    }
    tx.commit()?;
    Ok(Ok(due))
}

/// A batch can sit queued while its previous tasks finish. With the owner
/// lock held, recheck the selected occurrence and predecessor in the same
/// transaction that records the new run.
pub(super) fn begin_approved_run(
    db: &ContextDb,
    due: &store::Due,
    kind: &str,
    profile: &str,
    writer: (&str, u32),
    approved_restart: Option<i64>,
) -> rusqlite::Result<Option<i64>> {
    let run = db.with_connection(|conn| {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !store::same_slot(&tx, due)?
            || restart::pending_retry(&tx, due, kind)? != approved_restart
        {
            return Ok(None);
        }
        let run = restart::start_run_in(&tx, due, kind, profile, now_ms(), writer)?;
        mc_db::closed_chats::mark_run(&tx, run)?;
        tx.commit()?;
        Ok::<_, rusqlite::Error>(Some(run))
    })?;
    if run.is_some() {
        tell(db, &due.owner);
    }
    Ok(run)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dreamer::run::tests::Client;
    use std::sync::{atomic::AtomicBool, atomic::Ordering, OnceLock, Weak};

    const PROJECT: &str = "pj-run-all";

    fn task(kind: &str) -> (String, String) {
        (format!("swe:{kind}"), kind.to_owned())
    }

    fn settings_with(kinds: &[&str]) -> Settings {
        Settings {
            schedules: scheduled_kinds()
                .filter(|kind| !kinds.contains(kind))
                .map(|kind| (kind.to_owned(), String::new()))
                .collect(),
            ..Default::default()
        }
    }

    fn engine() -> Engine {
        Engine::new("run-all-test", crate::dreamer::tasks())
    }

    fn setup(engine: &Engine, settings: &Settings) -> (tempfile::TempDir, Arc<ContextDb>) {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
        let now = now_ms();
        assert!(engine.start(&db, now));
        engine.see_project(
            &db,
            PROJECT,
            dir.path().to_str().unwrap(),
            Arc::new(crate::memory_profile::bundled_swe().unwrap()),
            settings,
            now,
        );
        (dir, db)
    }

    fn due_times(db: &ContextDb) -> Value {
        db.with_connection(|conn| {
            store::manual_run_state(conn, &OwnerKey::project(PROJECT), now_ms())
        })
        .unwrap()
    }

    #[test]
    fn run_all_excludes_a_task_switched_off_before_its_old_schedule_is_rewritten() {
        let engine = engine();
        let was_on = settings_with(&["classify-memories"]);
        let (_dir, db) = setup(&engine, &was_on);
        let ready = engine
            .run_all_check(&db, &was_on, PROJECT, now_ms())
            .unwrap();
        assert_eq!(ready.tasks, [task("classify-memories")]);
        let off = settings_with(&[]);
        assert_eq!(
            engine.run_all_check(&db, &off, PROJECT, now_ms()),
            Err(RunNowRefused::NotScheduled)
        );
        assert_eq!(due_times(&db), ready.state);
    }

    #[test]
    fn run_all_excludes_workspace_tasks_even_with_a_leftover_project_schedule() {
        let engine = engine();
        let settings = settings_with(&["classify-memories", "curate-workspace"]);
        let (_dir, db) = setup(&engine, &settings);
        // The schedule key alone is not proof that the task belongs to the project.
        db.with_connection(|conn| {
            store::ensure_schedule(
                conn,
                &OwnerKey::project(PROJECT),
                "swe:curate-workspace",
                default_schedule("curate-workspace"),
                now_ms(),
            )
        })
        .unwrap();
        let checked = engine
            .run_all_check(&db, &settings, PROJECT, now_ms())
            .unwrap();
        assert_eq!(checked.tasks, [task("classify-memories")]);
    }

    #[tokio::test]
    async fn run_all_refuses_a_preview_when_live_schedules_change_its_task_list() {
        let engine = Arc::new(engine());
        let prior = settings_with(&["classify-memories", "compress-cues"]);
        let (_dir, db) = setup(&engine, &prior);
        let approved = engine
            .run_all_check(&db, &prior, PROJECT, now_ms())
            .unwrap();
        assert_eq!(approved.tasks.len(), 2);
        // Live settings can change before the saved schedule rows refresh.
        // The SQL transaction sees the same rows, not the new task selection.
        let current = settings_with(&["classify-memories"]);
        let checked = engine
            .run_all_check(&db, &current, PROJECT, now_ms())
            .unwrap();
        assert_eq!(checked.state, approved.state);
        assert_eq!(checked.tasks, [task("classify-memories")]);
        let client = Arc::new(Client::new(&[], &[]));
        assert_eq!(
            engine.run_all(&db, &client, &current, PROJECT, &approved),
            Err(RunNowRefused::SlotChanged)
        );
        assert_eq!(due_times(&db), approved.state);
    }

    #[tokio::test]
    async fn run_all_refuses_a_reservation_taken_after_its_running_check() {
        let caller = Arc::new(OnceLock::<Weak<Engine>>::new());
        let race = Arc::new(AtomicBool::new(false));
        let engine = Arc::new(engine().with_keeper_settings({
            let caller = Arc::clone(&caller);
            let race = Arc::clone(&race);
            move || {
                // This settings read happens after the initial running check:
                // give another run the reservation before Run All can claim it.
                if race.swap(false, Ordering::SeqCst) {
                    let engine = caller.get().unwrap().upgrade().unwrap();
                    assert!(engine.claim(&[OwnerKey::project(PROJECT)], "other-run"));
                }
                Some(Settings::default())
            }
        }));
        assert!(caller.set(Arc::downgrade(&engine)).is_ok());
        let settings = settings_with(&["keeper"]);
        let (_dir, db) = setup(&engine, &settings);
        let approved = engine
            .run_all_check(&db, &settings, PROJECT, now_ms())
            .unwrap();
        assert_eq!(approved.tasks, [task("keeper")]);
        race.store(true, Ordering::SeqCst);
        let client = Arc::new(Client::new(&[], &[]));
        assert_eq!(
            engine.run_all(&db, &client, &settings, PROJECT, &approved),
            Err(RunNowRefused::Locked)
        );
        assert_eq!(
            engine
                .running
                .lock()
                .unwrap()
                .get(&OwnerKey::project(PROJECT))
                .map(String::as_str),
            Some("other-run")
        );
        assert_eq!(due_times(&db), approved.state);
    }

    #[test]
    fn run_all_does_not_start_a_queued_occurrence_with_a_changed_predecessor() {
        let engine = engine();
        let settings = settings_with(&["classify-memories"]);
        let (_dir, db) = setup(&engine, &settings);
        let (task, kind) = task("classify-memories");
        let owner = OwnerKey::project(PROJECT);
        let (prior, resume_at) = db.with_connection(|conn| {
            let slot = store::schedule_of(conn, &owner, &task).unwrap().unwrap();
            let journal = json!([{"scheduled_run": {
                "schedule": slot.schedule, "due_at": slot.next_due_at - 120_000,
                "predecessor": null, "holder": "older-writer", "resume_at": slot.next_due_at,
                "disposition": "retry_scheduled",
            }}])
            .to_string();
            conn.execute(
                "INSERT INTO dream_task_runs(task, kind, level, owner_id, profile, started_at,
                                            ended_at, outcome, input_tokens, batches_json)
                 VALUES (?1, ?2, 'project', ?3, 'swe', 1, 2, 'interrupted', 20, ?4)",
                rusqlite::params![task, kind, PROJECT, journal],
            )
            .unwrap();
            (conn.last_insert_rowid(), slot.next_due_at)
        });
        let now = now_ms();
        let approved = engine.run_all_check(&db, &settings, PROJECT, now).unwrap();
        assert_eq!(approved.restarts[&task], prior);
        let slot = db.with_connection(|conn| {
            let slot = make_due(conn, &owner, &approved, now).unwrap().unwrap().remove(0);
            assert_eq!(slot.next_due_at, resume_at);
            // The journal can change without altering the schedule or the latest run id.
            conn.execute(
                "UPDATE dream_task_runs SET batches_json = json_remove(batches_json, '$[0].scheduled_run.resume_at')
                  WHERE id = ?1", [prior],
            ).unwrap();
            assert!(store::lock(conn, &owner, "this-writer", &task, now, now + 60_000).unwrap());
            slot
        });
        let run =
            begin_approved_run(&db, &slot, &kind, "swe", ("this-writer", 1), Some(prior)).unwrap();
        assert!(run.is_none());
        db.with_connection(|conn| {
            let runs: i64 = conn
                .query_row("SELECT count(*) FROM dream_task_runs", [], |r| r.get(0))
                .unwrap();
            assert_eq!(runs, 1);
            assert!(store::same_slot(conn, &slot).unwrap());
        });
    }

    #[test]
    fn run_all_does_not_restart_a_queued_occurrence_that_has_settled() {
        let engine = engine();
        let settings = settings_with(&["classify-memories"]);
        let (_dir, db) = setup(&engine, &settings);
        let (task, kind) = task("classify-memories");
        let owner = OwnerKey::project(PROJECT);
        let now = now_ms();
        let approved = engine.run_all_check(&db, &settings, PROJECT, now).unwrap();
        assert!(approved.restarts.is_empty());

        let (queued, next_due) = db.with_connection(|conn| {
            let queued = make_due(conn, &owner, &approved, now)
                .unwrap()
                .unwrap()
                .remove(0);
            // Another writer settled the slot after it was queued. There is
            // no interrupted run to resume, so only the slot check catches it.
            assert!(store::settle_slot(
                conn,
                &queued,
                &Settled::Ran { status: "applied" },
                None,
                now,
            )
            .unwrap());
            let next_due = store::schedule_of(conn, &owner, &task)
                .unwrap()
                .unwrap()
                .next_due_at;
            assert!(next_due > queued.next_due_at);
            assert!(store::lock(conn, &owner, "this-writer", &task, now, now + 60_000).unwrap());
            (queued, next_due)
        });

        let run = begin_approved_run(&db, &queued, &kind, "swe", ("this-writer", 1), None).unwrap();
        assert_eq!(run, None, "a settled occurrence must not start again");
        db.with_connection(|conn| {
            let current = store::schedule_of(conn, &owner, &task).unwrap().unwrap();
            assert_eq!(current.next_due_at, next_due);
        });
    }

    #[test]
    fn dreamer_run_all_changes_every_due_time_or_none() {
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let owner = OwnerKey::project("project");
        db.with_connection(|conn| {
            let now = 123_000;
            for task in ["one", "two"] {
                store::ensure_schedule(conn, &owner, task, "0 1 * * *", now).unwrap();
            }
            let state = store::manual_run_state(conn, &owner, now).unwrap();
            let approved = RunAll {
                state: state.clone(),
                tasks: vec![("one".into(), "one".into()), ("two".into(), "two".into())],
                restarts: BTreeMap::new(),
                seed: None,
            };
            conn.execute_batch(
                "CREATE TEMP TRIGGER fail_second BEFORE UPDATE ON dream_schedules
                   WHEN old.task = 'two' BEGIN SELECT RAISE(ABORT, 'second task refused'); END;",
            )
            .unwrap();
            assert!(make_due(conn, &owner, &approved, now).is_err());
            assert_eq!(store::manual_run_state(conn, &owner, now).unwrap(), state);
            conn.execute_batch("DROP TRIGGER fail_second").unwrap();
            let due = make_due(conn, &owner, &approved, now).unwrap().unwrap();
            assert_eq!(due.len(), 2);
            assert_eq!(store::due(conn, now).unwrap(), due);
            assert!(due
                .iter()
                .all(|slot| slot.next_due_at == now && slot.schedule == "0 1 * * *"));
        });
    }
}
