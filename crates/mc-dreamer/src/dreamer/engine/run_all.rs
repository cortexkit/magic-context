use super::*;

/// What a preview saw on disk and which project tasks the pack can run.
#[derive(Debug, PartialEq)]
pub struct RunAll {
    pub state: Value,
    /// (Schedule id, task kind) in schedule order.
    pub tasks: Vec<(String, String)>,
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
        if !self.recovery.lock().expect("dreamer recovery").ready {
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
                let on = state["schedules"].as_array()?.iter().any(|row| {
                    row[0] == id && row[1].as_str().is_some_and(|cron| !cron.trim().is_empty())
                });
                on.then(|| (id.to_owned(), kind.to_owned()))
            })
            .collect();
        tasks.sort_unstable();
        if tasks.is_empty() {
            return Err(RunNowRefused::NotScheduled);
        }
        Ok(RunAll { state, tasks })
    }

    pub fn run_all<C: RunnerClient + Router + Send + Sync + 'static>(
        self: &Arc<Self>,
        db: &Arc<ContextDb>,
        client: &Arc<C>,
        settings: &Settings,
        project: &str,
        approved: &RunAll,
    ) -> Result<(), RunNowRefused> {
        let now = now_ms();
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
        let (engine, db, client, settings) =
            (self.clone(), db.clone(), client.clone(), settings.clone());
        self.spawn(async move {
            for due in due {
                // Keep the reservation across the list so the timer cannot
                // start a second project task. Each still takes its own lease
                // and lock and settles the now-due slot as usual.
                engine
                    .running
                    .lock()
                    .expect("dreamer runs")
                    .insert(owner.clone(), due.task.clone());
                let run = engine.run_due(
                    &db,
                    &*client,
                    &settings,
                    due,
                    &owner.owner_id,
                    &root,
                    &profile,
                    None,
                );
                crate::job_panic::caught(RUN_JOB, &owner.owner_id, run).await;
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
    let mut due = Vec::new();
    for (task, _) in &approved.tasks {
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

#[cfg(test)]
mod tests {
    use super::*;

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
