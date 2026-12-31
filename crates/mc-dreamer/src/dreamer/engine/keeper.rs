//! Drive the keeper's durable passes from the dreamer schedule. A scheduled
//! retry gets a new run record but can continue the same keeper pass.

use super::*;
use crate::dreamer::cron;
use crate::dreamer::tasks::keeper::{daily_list, finalize, gate, proposals, select, session};
use crate::memory_profile::visibility::Reader;
use chrono::{DateTime, Local, NaiveDate};
use rusqlite::{params, OptionalExtension};

pub(super) use session::{recover_started as left_started, Recovery, KIND};

pub(super) struct Run<'a, C> {
    pub db: &'a Arc<ContextDb>,
    pub client: &'a C,
    pub settings: &'a Settings,
    pub due: &'a store::Due,
    pub project: &'a str,
    pub root: &'a str,
    pub profile: &'a Profile,
    pub run_id: i64,
    pub workspace: Option<&'a WorkspaceMembers>,
    pub locks: &'a [OwnerKey],
    pub leases: &'a [Lease],
}

struct PassDate {
    run: String,
    folder: std::path::PathBuf,
    date: NaiveDate,
    resume: bool,
}

fn local_date(now: i64) -> NaiveDate {
    DateTime::from_timestamp_millis(now)
        .expect("module clock is within the calendar")
        .with_timezone(&Local)
        .date_naive()
}

impl PassDate {
    fn open(
        db: &ContextDb,
        due: &store::Due,
        run: i64,
        root: &str,
        now: i64,
    ) -> Result<Self, String> {
        let today = local_date(now);
        let previous = db
            .with_connection(|conn| {
                conn.query_row(
                    "SELECT p.run_id,p.project_folder,p.pass_date,r.started_at
               FROM keeper_passes p LEFT JOIN dream_task_runs r ON r.id=CAST(p.run_id AS INTEGER)
              WHERE p.project_id=?1 AND p.status='open'
              ORDER BY p.pass_date DESC,p.rowid DESC LIMIT 1",
                    [&due.owner.owner_id],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, Option<i64>>(3)?,
                        ))
                    },
                )
                .optional()
            })
            .map_err(|error| error.to_string())?;
        if let Some((run, folder, date, started)) = previous {
            let date: NaiveDate = date
                .parse()
                .map_err(|error: chrono::ParseError| error.to_string())?;
            // A retry can wake after midnight, but the next scheduled night
            // takes precedence once its own slot is due.
            let before_next_slot = started
                .and_then(|at| cron::next_due(&due.schedule, at))
                .is_some_and(|next| due.next_due_at < next);
            if folder == root && (date == today || before_next_slot) {
                return Ok(Self {
                    run,
                    folder: folder.into(),
                    date,
                    resume: true,
                });
            }
            if folder != root {
                // A retry must not discover lines or reopen planned sessions
                // in the folder that was replaced in the project registry.
                close_pass(db, &run)?;
            }
        }
        Ok(Self {
            run: run.to_string(),
            folder: root.into(),
            date: today,
            resume: false,
        })
    }
}

impl Engine {
    pub(super) fn keeper_lists_on_tick(&self, db: &ContextDb, settings: &Settings, now: i64) {
        if let Err(error) = daily_list::on_tick(db, local_date(now), |project| {
            self.keeper_listed(project, settings)
        }) {
            tracing::warn!(target: "mc_module::dreamer::engine::keeper", %error, "ck-mc: dreamer: sealing keeper lists failed");
        }
    }

    pub fn with_keeper_settings(
        mut self,
        read: impl Fn() -> Option<Settings> + Send + Sync + 'static,
    ) -> Self {
        self.keeper_settings = Some(Arc::new(read));
        self
    }

    pub(super) fn keeper_listed(&self, project: &str, fallback: &Settings) -> bool {
        if crate::memory_levels::is_reserved_project_key(project) {
            return false;
        }
        match &self.keeper_settings {
            Some(read) => read().is_some_and(|current| current.keeper_runs_for(project)),
            None => fallback.keeper_runs_for(project),
        }
    }

    /// The confidence a row-changing keeper verdict needs to apply itself.
    /// Read live like the keeper project list, so an edit applies without
    /// a restart.
    pub(super) fn keeper_apply_min_confidence(&self, fallback: &Settings) -> u64 {
        match &self.keeper_settings {
            Some(read) => read()
                .map(|current| current.apply_min_confidence)
                .unwrap_or(fallback.apply_min_confidence),
            None => fallback.apply_min_confidence,
        }
    }

    /// End the keeper sessions in `left`, which were left started, and apply
    /// the verdicts they saved. One whose project hasn't been seen in this
    /// process stays in `left`: the project's pack decides what the keeper may
    /// change. Where the keeper doesn't run (any more), nothing is applied, so
    /// that session is closed without waiting. One that can't be ended stays in
    /// `left` too and keeps only its own project's keeper from running; the
    /// others are still ended, and the first error is returned.
    pub(super) fn recover_keeper(
        &self,
        db: &ContextDb,
        now: i64,
        left: &mut Vec<Recovery>,
    ) -> Result<(), String> {
        let Some(read) = &self.keeper_settings else {
            left.clear();
            return Ok(());
        };
        let mut failed = None;
        let mut next = 0;
        while let Some(saved) = left.get(next) {
            let profile = self
                .projects
                .lock()
                .expect("dreamer projects")
                .get(&saved.project)
                .map(|seen| Arc::clone(&seen.profile));
            let runs = self.keeper_listed(&saved.project, &Settings::default());
            if runs && profile.is_none() {
                next += 1;
                continue;
            }
            let reviews = profile
                .as_ref()
                .is_some_and(|profile| gate::declaration(profile).is_some());
            let branches = read()
                .and_then(|settings| settings.branches.get(&saved.project).cloned())
                .unwrap_or_default();
            let apply_min_confidence = self.keeper_apply_min_confidence(&Settings::default());
            let ended = finalize::session(
                db,
                &saved.key,
                finalize::Policy {
                    branches: &branches,
                    listed: &|project| reviews && self.keeper_listed(project, &Settings::default()),
                    today: local_date(now),
                    now,
                    reader: &profile
                        .as_deref()
                        .map(Reader::for_profile)
                        .unwrap_or_default(),
                    categories: &profile.as_deref().map(gate::categories).unwrap_or_default(),
                    apply_min_confidence,
                },
            );
            match ended {
                Ok(_) => {
                    left.remove(next);
                }
                Err(error) => {
                    failed.get_or_insert(error);
                    next += 1;
                }
            }
        }
        failed.map_or(Ok(()), Err)
    }

    /// End the keeper session that a run of `owner` left started because it
    /// panicked or failed, for example while the store was busy, as startup
    /// ends one a stopped process left: while it stands, the project can start
    /// no other. Called while the run still holds `owner`'s lock, without which
    /// the session could be another process's own.
    pub(super) fn free_keeper(&self, db: &ContextDb, owner: &OwnerKey) {
        if owner.level != "project" {
            return;
        }
        let now = now_ms();
        let held = db.with_connection(|conn| {
            store::renew_all(
                conn,
                std::slice::from_ref(owner),
                &self.holder,
                now + LOCK_MS,
            )
        });
        if matches!(held, Ok(false)) {
            return;
        }
        // The verdicts themselves may be what panicked. The run has to be
        // settled and its lock let go all the same.
        let freed = held.is_ok()
            && matches!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut left = session::recover_started(db)?;
                    left.retain(|saved| saved.project == owner.owner_id);
                    self.recover_keeper(db, now, &mut left)?;
                    // The project lost its pack meanwhile; its sessions end
                    // when it has one again.
                    self.recovery
                        .lock()
                        .expect("dreamer recovery")
                        .waiting
                        .append(&mut left);
                    Ok::<_, String>(())
                })),
                Ok(Ok(()))
            );
        if !freed {
            tracing::warn!(
                target: "mc_module::dreamer::engine::keeper",
                project = %owner.owner_id,
                "ck-mc: dreamer: ending the keeper session that a failed run left failed; the project's next keeper run fails and tries this again"
            );
        }
    }

    pub(super) async fn run_keeper<C: RunnerClient + Router>(
        self: &Arc<Self>,
        work: Run<'_, C>,
    ) -> RunEnd {
        let mut end = RunEnd::default();
        if let Err(error) = self.keeper_pass(&work, &mut end).await {
            end.outcome = "failed".into();
            end.error = Some(error);
        } else if end.outcome.is_empty() {
            end.outcome = "nothing_to_do".into();
            end.error
                .get_or_insert_with(|| "the keeper found no work to do".into());
        }
        end
    }

    async fn keeper_pass<C: RunnerClient + Router>(
        self: &Arc<Self>,
        work: &Run<'_, C>,
        end: &mut RunEnd,
    ) -> Result<(), String> {
        if !self.keeper_listed(work.project, work.settings) {
            return Ok(());
        }
        let memory_reader = Reader::for_profile(work.profile);
        let categories = gate::categories(work.profile);
        let authorize = self.batch_authority(
            work.due,
            work.project,
            &work.profile.digest,
            crate::memory_profile::visibility::generation(),
        );
        let now = now_ms();
        let deletion_fence = super::nightly_deletion_fence(work.db, &work.due.owner)
            .map_err(|error| error.to_string())?;
        let active = PassDate::open(work.db, work.due, work.run_id, work.root, now)?;
        if !active.resume {
            daily_list::seal_earlier(work.db, work.project, active.date)?;
        }
        let branches = work
            .settings
            .branches
            .get(work.project)
            .cloned()
            .unwrap_or_default();
        let worktrees = Arc::new(
            session::Worktrees::discover(work.project.into(), active.folder, branches).await?,
        );
        if !self.keeper_listed(work.project, work.settings) || !authorize() {
            return Ok(());
        }
        // Before this pass plans its groups of memories, so a closed
        // proposal's memory can be selected again tonight.
        proposals::recheck_watches(
            work.db,
            work.project,
            Some(&worktrees.lines),
            &memory_reader,
        )?;

        let night = select::Night {
            run: &active.run,
            project: work.project,
            folder: &worktrees.folder,
            date: active.date,
            now: now_ms(),
            lines: &worktrees.lines,
            reader: &memory_reader,
            categories: &categories,
        };
        // On reopen, keep the plan. After an account wait, the next attempt
        // can reserve any slots the stopped session did not charge.
        let retry = active.resume && waiting(work.db, work.due)?;
        let candidates = if !active.resume || retry {
            Some(select::candidates(work.db, &night)?)
        } else {
            None
        };
        let has_work = !worktrees.lines.shown.is_empty()
            && (!session::planned(work.db, &active.run)?.is_empty()
                || candidates.as_ref().is_some_and(|ids| !ids.is_empty())
                    && !session::daily_budget_spent(work.db, work.project, active.date)?);
        // Copying the project's files costs a read of every one, so it waits
        // until a session will need them. It still comes before the plan is
        // saved: a pass whose copy fails must not leave memories reserved.
        let ready = if has_work {
            match crate::dreamer::plan::select_reader(work.client, work.root).await {
                Ok(reader) => {
                    let pass = Arc::new(session::Pass::refresh(worktrees.clone()).await?);
                    if !self.keeper_listed(work.project, work.settings) || !authorize() {
                        return Ok(());
                    }
                    Some(Ok((reader, pass)))
                }
                Err(reason) => Some(Err(reason)),
            }
        } else {
            None
        };
        if let Some(candidates) = candidates {
            select::plan(work.db, &night, candidates)?;
        }
        close_older_passes(work.db, work.project, active.date)?;
        if session::planned(work.db, &active.run)?.is_empty() {
            end.error = Some(
                if session::daily_budget_spent(work.db, work.project, active.date)? {
                    format!(
                        "the keeper's review budget for {} is already spent",
                        active.date
                    )
                } else {
                    "there are no memories ready for keeper review".into()
                },
            );
            return finish_pass(work.db, &active.run);
        }
        let (reader, pass) = match ready {
            Some(Ok(ready)) => ready,
            // Without a line to show, sessions planned earlier have nothing
            // to read.
            None => return close_pass(work.db, &active.run),
            Some(Err(reason)) => {
                close_pass(work.db, &active.run)?;
                end.skip(SkipReason::new(SkipKind::NoCodeReader, reason));
                return Ok(());
            }
        };
        let guidance = crate::dreamer::guidance::for_run(work.client, work.workspace)
            .await
            .ok();
        let mut options = session::SessionOptions {
            spend_work: Some(work.due.spend_work()),
            profile: Arc::new(work.profile.clone()),
            task_id: work.due.task.clone(),
            workspace_rules: guidance,
            embedding: self
                .embedding
                .as_ref()
                .and_then(|source| source(work.root))
                .map(|mut provider| {
                    provider.set_spend_project(Some(work.project));
                    provider
                }),
            authorize: None,
            deletion_fence: Some(deletion_fence.clone()),
        };
        while let Some(planned) = session::planned(work.db, &active.run)?.into_iter().next() {
            if !work
                .db
                .with_connection(|conn| deletion_fence.permits(conn, false))
                .map_err(|error| error.to_string())?
            {
                close_pass(work.db, &active.run)?;
                end.skip(super::input_deleted());
                return Ok(());
            }
            if !self.keeper_listed(work.project, work.settings) || !authorize() {
                close_pass(work.db, &active.run)?;
                break;
            }
            if let Some(reason) = self.carrier_refused(&work.due.owner, work.project) {
                close_pass(work.db, &active.run)?;
                end.skip(reason);
                break;
            }
            let lock_ms = session::DEADLINE.as_millis() as i64 + 5 * 60_000;
            if !work
                .db
                .with_connection(|conn| {
                    store::renew_all(conn, work.locks, &self.holder, now_ms() + lock_ms)
                })
                .is_ok_and(|held| held)
            {
                return Err("the project lock passed to another writer".into());
            }
            let gens = match self.fence(work.db, work.run_id, work.leases).await {
                Ok(gens) => gens,
                Err((outcome, reason)) => {
                    end.outcome = outcome.into();
                    end.error = Some(reason);
                    break;
                }
            };
            let dispatch = super::SendAuthority::new(
                authorize.clone(),
                work.leases,
                &gens,
                self.clock.clone(),
            );
            options.authorize = Some(dispatch.check.clone());
            let key = planned.key;
            let session_end = session::run_session(
                work.client,
                work.db.clone(),
                pass.clone(),
                key.clone(),
                &reader,
                options.clone(),
            )
            .await?;
            if session_end.started {
                // The reviewer can answer after the role's window closed. The
                // next computer may have begun by then, so each verdict is
                // applied only while the grant it was asked under stands.
                for lease in work.leases {
                    lease.refresh().await;
                }
                let now = now_ms();
                let apply_min_confidence = self.keeper_apply_min_confidence(work.settings);
                finalize::session(
                    work.db,
                    &key,
                    finalize::Policy {
                        branches: &pass.branches,
                        listed: &|project| {
                            self.keeper_listed(project, work.settings) && (dispatch.check)()
                        },
                        today: local_date(now),
                        now,
                        reader: &memory_reader,
                        categories: &categories,
                        apply_min_confidence,
                    },
                )?;
            }
            if !work
                .db
                .with_connection(|conn| deletion_fence.permits(conn, false))
                .map_err(|error| error.to_string())?
            {
                close_pass(work.db, &active.run)?;
                end.skip(super::input_deleted());
                return Ok(());
            }
            if let Some(reason) = dispatch.lease_loss() {
                record_usage(
                    end,
                    session_end.result.as_ref().and_then(super::run::task_usage),
                );
                end.outcome = "lease_lost".into();
                end.error = Some(reason);
                return Ok(());
            }
            if !self.keeper_listed(work.project, work.settings) {
                return close_pass(work.db, &active.run);
            }
            if let Some(result) = session_end.result {
                if self.record_keeper_result(end, work.due, result) {
                    if end.outcome != "waiting" {
                        close_pass(work.db, &active.run)?;
                    }
                    return Ok(());
                }
            }
        }
        finish_pass(work.db, &active.run)
    }

    /// Return true when the scheduler, not this pass, must start the next
    /// session. Verdicts saved by the stopped session have been finalized.
    fn record_keeper_result(
        &self,
        end: &mut RunEnd,
        due: &store::Due,
        result: Result<TaskReply, TaskError>,
    ) -> bool {
        match result {
            Ok(reply) => {
                record_batch(end, &reply);
                if end.outcome.is_empty() {
                    end.outcome = "applied".into();
                }
            }
            Err(TaskError::AccountWait {
                wait,
                usage,
                pre_admission_no_model,
                ..
            }) => {
                end.pre_admission_route_wait = pre_admission_no_model;
                let placement_hold = wait.is_placement_changed();
                let wait_until = if placement_hold {
                    crate::summary::placement::next_schedule_wait_ms(&due.schedule, wait.until_ms)
                } else {
                    wait.until_ms
                };
                let (input, output) = record_usage(end, usage.as_deref());
                end.batches
                    .push(json!({"input_tokens": input, "output_tokens": output,
                    "wait_until": wait_until, "code": wait.code}));
                end.error = Some(if placement_hold {
                    crate::summary::placement::task_error_text()
                } else {
                    match wait.person_ending.as_deref() {
                        Some(message) if !message.is_empty() => format!("{}: {message}", wait.code),
                        _ => wait.code.clone(),
                    }
                });
                if wait.code == ROUTING_NOT_READY && self.routing_refusal_limit_reached(due) {
                    end.outcome = "failed".into();
                    end.failure_class = Some("model".into());
                } else {
                    end.outcome = "waiting".into();
                }
                return true;
            }
            Err(TaskError::Failed { error, usage, .. }) => {
                let (input, output) = record_usage(end, usage.as_ref());
                end.batches
                    .push(json!({"input_tokens": input, "output_tokens": output, "error": error}));
                end.outcome = "failed".into();
                end.failure_class = Some("model".into());
                end.error = Some(error);
            }
            Err(TaskError::BudgetStopped(usage)) => {
                record_usage(end, usage.as_ref());
                end.outcome = "budget_stopped".into();
                return true;
            }
            Err(TaskError::Cancelled(usage)) => {
                record_usage(end, usage.as_ref());
                return true;
            }
            Err(TaskError::PackChanged(usage)) => {
                record_usage(end, usage.as_ref());
                end.skip(SkipReason::new(
                    SkipKind::PackChanged,
                    "the project's memory pack changed",
                ));
                return true;
            }
            Err(TaskError::Skipped(skipped)) => record_batch(end, &skipped.reply),
        }
        false
    }
}

fn waiting(db: &ContextDb, due: &store::Due) -> Result<bool, String> {
    db.with_connection(|conn| {
        conn.query_row(
            "SELECT COALESCE(last_status='waiting',0) FROM dream_schedules
          WHERE level=?1 AND owner_id=?2 AND task=?3",
            params![due.owner.level, due.owner.owner_id, due.task],
            |row| row.get(0),
        )
    })
    .map_err(|error| error.to_string())
}

fn close_pass(db: &ContextDb, run: &str) -> Result<(), String> {
    db.with_connection(|conn| -> rusqlite::Result<()> {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE keeper_passes SET status='closed' WHERE run_id=?1 AND status='open'",
            [run],
        )?;
        tx.execute(
            "UPDATE keeper_sessions SET status='closed' WHERE run_id=?1 AND status='planned'",
            [run],
        )?;
        tx.execute(
            "UPDATE keeper_session_memories SET reserved=0 WHERE run_id=?1 AND reserved=1",
            [run],
        )?;
        tx.commit()
    })
    .map_err(|error| error.to_string())
}

fn close_older_passes(db: &ContextDb, project: &str, date: NaiveDate) -> Result<(), String> {
    db.with_connection(|conn| {
        conn.execute("UPDATE keeper_passes AS p SET status='closed'
             WHERE project_id=?1 AND pass_date<?2 AND status='open' AND NOT EXISTS
                (SELECT 1 FROM keeper_sessions s WHERE s.run_id=p.run_id AND s.status IN ('planned','started'))",
            params![project, date.to_string()]).map(drop)
    }).map_err(|error| error.to_string())
}

fn finish_pass(db: &ContextDb, run: &str) -> Result<(), String> {
    db.with_connection(|conn| {
        conn.execute("UPDATE keeper_passes AS p SET status='finalized' WHERE run_id=?1 AND status='open'
            AND NOT EXISTS (SELECT 1 FROM keeper_sessions s WHERE s.run_id=p.run_id AND s.status IN ('planned','started'))", [run]).map(drop)
    })
    .map_err(|error| error.to_string())
}

#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
pub mod tests {
    use super::*;
    use crate::dreamer::run::tests::{dispatch_fence::DispatchFence, Client, Ends};
    use crate::dreamer::tasks::keeper::lines::Lines;
    use chrono::TimeZone;
    use cortexkit_role_llm_runner::run::{states as run_states, RunResult};

    fn at(day: u32, hour: u32) -> i64 {
        Local
            .with_ymd_and_hms(2026, 12, day, hour, 0, 0)
            .unwrap()
            .timestamp_millis()
    }

    struct KeeperFixture {
        _dir: tempfile::TempDir,
        db: Arc<ContextDb>,
        engine: Arc<Engine>,
        settings: Settings,
        project: String,
    }

    impl KeeperFixture {
        fn new(memories: i64) -> Self {
            Self::with_engine(
                memories,
                Engine::new("keeper", crate::dreamer::tasks())
                    .with_leases(crate::dreamer::lease_double::SampleLeases::granting()),
            )
        }

        fn with_engine(memories: i64, engine: Engine) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = crate::dreamer::git_path::canonicalize_for_git(dir.path()).unwrap();
            let project = format!(
                "keeper-test-{}",
                root.file_name().unwrap().to_str().unwrap()
            );
            let git = |args: &[&str]| {
                use crate::dreamer::checkout::{run_git_within, GIT_TIMEOUT};
                run_git_within(&root, args, GIT_TIMEOUT).unwrap();
            };
            git(&["init", "-b", "main"]);
            git(&[
                "-c",
                "user.name=Keeper Test",
                "-c",
                "user.email=keeper@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-m",
                "start keeper test",
            ]);
            let db = Arc::new(ContextDb::create_for_tests(&root.join("context.db")).unwrap());
            // Running sessions are registered for the whole process, by the
            // number of their run, and tests run beside each other.
            static FIXTURES: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
            let runs_before = 1000 * FIXTURES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            db.with_connection(|conn| {
                conn.execute(
                    "INSERT INTO sqlite_sequence(name, seq) VALUES ('dream_task_runs', ?1)",
                    [runs_before],
                )
                .unwrap();
                let mut insert = conn.prepare(
                    "INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,
                       source_type,revision,first_seen_at,created_at,updated_at,last_seen_at)
                     VALUES (?1,'project',?2,'swe:architecture','ARCHITECTURE',?3,?3,'historian',1,1,1,1,1)",
                ).unwrap();
                for id in 1..=memories {
                    insert.execute(params![id, project, format!("Rule number {id}")]).unwrap();
                }
            });
            let engine = Arc::new(engine);
            let settings = Settings::default();
            engine.see_project(
                &db,
                &project,
                root.to_str().unwrap(),
                Arc::new(crate::memory_profile::bundled_swe().unwrap()),
                &settings,
                now_ms(),
            );
            Self {
                _dir: dir,
                db,
                engine,
                settings,
                project,
            }
        }

        /// Where a pass copies the project's files for its sessions.
        fn mirror(&self) -> std::path::PathBuf {
            crate::dreamer::git_path::canonicalize_for_git(&std::env::temp_dir())
                .unwrap()
                .join("mc-keeper-mirror-tests")
                .join("magic-context")
                .join("keeper")
                .join(&self.project)
        }

        async fn run(&self, client: &Arc<Client>) -> (String, Option<String>, Option<String>, i64) {
            let (dispatch, fence) = DispatchFence::observe(client);
            let (_, id) = self
                .engine
                .run_now(
                    &self.db,
                    &dispatch,
                    &self.settings,
                    &self.project,
                    KIND,
                    None,
                )
                .unwrap();
            drop(dispatch);
            fence.settled(&self.engine).await;
            self.db.with_connection(|conn| conn.query_row(
                "SELECT outcome, failure_class, error, input_tokens FROM dream_task_runs WHERE id=?1 AND ended_at IS NOT NULL",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )).unwrap()
        }
    }

    #[cfg(all(test, feature = "memory-replica"))]
    fn keeper_on_a_test_clock() -> (KeeperFixture, Arc<std::sync::atomic::AtomicU64>) {
        use crate::dreamer::lease_double::{notices, SampleLeases, Step};
        use std::sync::atomic::{AtomicU64, Ordering};

        let leases = SampleLeases::new();
        leases.default_script(
            notices("lapsed.json", "dreamer.workspace_02")
                .into_iter()
                .map(Step::Notice)
                .collect(),
        );
        let now = Arc::new(AtomicU64::new(100_500));
        let clock = Arc::new({
            let now = now.clone();
            move || now.load(Ordering::SeqCst)
        });
        let engine = Engine::new("keeper", crate::dreamer::tasks())
            .with_leases(leases)
            .with_clock(clock);
        (KeeperFixture::with_engine(3, engine), now)
    }

    #[cfg(feature = "memory-replica")]
    #[tokio::test]
    async fn a_keeper_cannot_send_after_its_role_expires_during_child_setup() {
        use std::sync::atomic::Ordering;

        let (fixture, now) = keeper_on_a_test_clock();
        let mut client = Client::new(&["p/a"], &[Ends::Reply("done")]);
        client.plans = vec!["ra"];
        client.catalog = Ok(vec![("read", &["code.read/v1"])]);
        client.before_child_temperature =
            Some(Box::new(move |_| now.store(146_000, Ordering::SeqCst)));
        let client = Arc::new(client);
        let (outcome, _, error, _) = fixture.run(&client).await;
        assert!(client.sends.lock().unwrap().is_empty());
        assert_eq!(outcome, "lease_lost", "{error:?}");
        let _ = std::fs::remove_dir_all(fixture.mirror());
    }

    #[cfg(feature = "memory-replica")]
    #[tokio::test]
    async fn a_keeper_does_not_apply_saved_verdicts_after_losing_its_role_on_a_retry() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        for lose_role in [false, true] {
            let (fixture, now) = keeper_on_a_test_clock();
            let submitted = json!({"name":"submit","arguments":{"verdicts":[{
                "id":1,"verdict":"keep","confidence":91,"proof":"code","evidence":[],
                "checked":"Read the current rule.","note":"Still true."
            }]}});
            let mut client = Client::new(
                &["p/a", "p/b"],
                &[
                    Ends::KeeperTools(vec![submitted], Box::new(Ends::StepCapped(1))),
                    Ends::Reply("done"),
                ],
            );
            client.plans = vec!["ra", "rb"];
            client.catalog = Ok(vec![("read", &["code.read/v1"])]);
            client.keeper_tool = Some(|body, keeper, route| {
                Box::pin(async move {
                    let call: Value = serde_json::from_slice(body).unwrap();
                    let reply = keeper
                        .tool(
                            &route.session,
                            call["name"].as_str().unwrap(),
                            call["arguments"].clone(),
                            None,
                        )
                        .await
                        .unwrap();
                    Ok(serde_json::to_vec(&reply).unwrap())
                })
            });
            let reads = AtomicUsize::new(0);
            client.before_child_temperature = Some(Box::new(move |_| {
                if reads.fetch_add(1, Ordering::SeqCst) != 0 && lose_role {
                    now.store(146_000, Ordering::SeqCst);
                }
            }));
            let client = Arc::new(client);
            let (outcome, _, error, _) = fixture.run(&client).await;
            assert_eq!(
                outcome,
                if lose_role { "lease_lost" } else { "applied" },
                "{error:?}"
            );
            let receipts = fixture
                .db
                .with_connection(|conn| {
                    conn.query_row(
                        "SELECT count(*) FROM keeper_receipts WHERE memory_id=1",
                        [],
                        |row| row.get::<_, i64>(0),
                    )
                })
                .unwrap();
            assert_eq!(
                receipts,
                i64::from(!lose_role),
                "only an authorized keeper may finalize the saved verdict"
            );
            let _ = std::fs::remove_dir_all(fixture.mirror());
        }
    }

    #[cfg(feature = "memory-replica")]
    #[tokio::test]
    async fn a_keeper_does_not_apply_a_verdict_that_arrives_after_its_role_ended() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::OnceLock;

        // The scripted tool is a plain function, so it finds the clock here.
        static CLOCK: OnceLock<Arc<AtomicU64>> = OnceLock::new();
        let (fixture, now) = keeper_on_a_test_clock();
        CLOCK.set(now).unwrap();
        let submitted = json!({"name":"submit","arguments":{"verdicts":[{
            "id":1,"verdict":"keep","confidence":91,"proof":"code","evidence":[],
            "checked":"Read the current rule.","note":"Still true."
        }]}});
        let mut client = Client::new(
            &["p/a"],
            &[Ends::KeeperTools(
                vec![submitted],
                Box::new(Ends::Reply("done")),
            )],
        );
        client.plans = vec!["ra"];
        client.catalog = Ok(vec![("read", &["code.read/v1"])]);
        client.keeper_tool = Some(|body, keeper, route| {
            Box::pin(async move {
                let call: Value = serde_json::from_slice(body).unwrap();
                let reply = keeper
                    .tool(
                        &route.session,
                        call["name"].as_str().unwrap(),
                        call["arguments"].clone(),
                        None,
                    )
                    .await
                    .unwrap();
                CLOCK.get().unwrap().store(146_000, Ordering::SeqCst);
                Ok(serde_json::to_vec(&reply).unwrap())
            })
        });
        let client = Arc::new(client);
        let (outcome, _, error, _) = fixture.run(&client).await;
        assert_eq!(outcome, "lease_lost", "{error:?}");
        {
            let sends = client.sends.lock().unwrap();
            assert_eq!(sends.len(), 1);
            let child = &sends[0].0.session.session;
            let run_name = fixture
                .db
                .with_connection(|conn| {
                    let run: i64 =
                        conn.query_row("SELECT id FROM dream_task_runs", [], |row| row.get(0))?;
                    store::runner_name(conn, &run.to_string())
                })
                .unwrap();
            assert_eq!(*child, format!("mc-dream:keeper-{run_name}-0:0.0"));
        }
        let (receipts, verdicts, open) = fixture
            .db
            .with_connection(|conn| {
                conn.query_row(
                    "SELECT (SELECT count(*) FROM keeper_receipts),
                            (SELECT count(*) FROM keeper_verdicts),
                            (SELECT count(*) FROM keeper_sessions WHERE status='started')",
                    [],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, i64>(2)?,
                        ))
                    },
                )
            })
            .unwrap();
        assert_eq!((receipts, verdicts, open), (0, 0, 0));
        let _ = std::fs::remove_dir_all(fixture.mirror());
    }

    #[tokio::test]
    async fn route_retry_reopens_the_keeper_pass_only_on_a_normal_round() {
        use chrono::Timelike;

        let mut fixture = KeeperFixture::new(240);
        let now = now_ms();
        let reset = now + 30 * 60_000;
        let hour = (Local::now().hour() + 4) % 24;
        fixture
            .settings
            .schedules
            .insert(KIND.into(), format!("0 {hour} * * *"));
        fixture
            .engine
            .due_packs(&fixture.db, &fixture.settings, now)
            .unwrap();
        fixture.db.with_connection(|conn| conn.execute(
            "UPDATE dream_schedules SET next_due_at=CASE WHEN task LIKE '%:keeper' THEN ?1 ELSE ?2 END
               WHERE next_due_at IS NOT NULL",
            params![now, reset + 60_000],
        )).unwrap();
        let mut client = Client::new(&[], &[]);
        client.catalog = Ok(vec![("read", &["code.read/v1"])]);
        client.refuse = Some(crate::routing::RouteError {
            code: "no_route".into(),
            message: "no available model".into(),
            detail: Some(json!({"reason": "no_available_model", "reset_at_ms": reset})),
        });
        let client = Arc::new(client);
        DispatchFence::tick(
            &fixture.engine,
            &fixture.db,
            &client,
            &fixture.settings,
            now,
        )
        .settled(&fixture.engine)
        .await;
        let observed = || {
            fixture
                .db
                .with_connection(|conn| {
                    let passes =
                        conn.query_row("SELECT count(*) FROM keeper_passes", [], |row| {
                            row.get::<_, i64>(0)
                        })?;
                    let mut query = conn
                        .prepare("SELECT outcome FROM dream_task_runs WHERE kind=?1 ORDER BY id")?;
                    let runs = query
                        .query_map([KIND], |row| row.get::<_, String>(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    Ok::<_, rusqlite::Error>((passes, runs))
                })
                .unwrap()
        };
        assert_eq!(observed(), (1, vec!["waiting".into()]));
        let receipt = now_ms() + 1;
        fixture.engine.retry_routes(&fixture.db, receipt);
        assert_eq!(client.selects.lock().unwrap().len(), 1);
        DispatchFence::tick(
            &fixture.engine,
            &fixture.db,
            &client,
            &fixture.settings,
            receipt + 60_000,
        )
        .settled(&fixture.engine)
        .await;
        assert_eq!(observed(), (1, vec!["waiting".into(), "waiting".into()]));
        assert_eq!(client.selects.lock().unwrap().len(), 2);
        assert!(client.sends.lock().unwrap().is_empty());
    }

    /// A send can wait in line and then end at a spending limit. Its words
    /// never ran, so the night's budget keeps the memories it held.
    #[tokio::test]
    async fn keeper_sends_that_end_at_a_spending_limit_release_their_slots() {
        use cortexkit_role_llm_runner::send::{states, SendReply, REASON_SPEND_LIMIT_REACHED};

        let fixture = KeeperFixture::new(3);
        let mut client = Client::new(
            &["p/a"],
            &[Ends::Result(Box::new(RunResult::new(
                "run",
                run_states::ERROR,
            )))],
        );
        client.plans = vec!["ra"];
        client.catalog = Ok(vec![("read", &["code.read/v1"])]);
        client.send_replies.get_mut().unwrap().extend([
            SendReply::new(states::PENDING),
            SendReply::new(states::NOT_DELIVERED)
                .with_run_id("run")
                .with_reason(REASON_SPEND_LIMIT_REACHED),
        ]);
        let (outcome, ..) = fixture.run(&Arc::new(client)).await;
        assert_eq!(outcome, "waiting");
        let held: i64 = fixture.db.with_connection(|conn| {
            conn.query_row(
                "SELECT COALESCE(sum(charged_count),0) FROM keeper_daily_slot_counts",
                [],
                |row| row.get(0),
            )
            .unwrap()
        });
        assert_eq!(held, 0);
        let _ = std::fs::remove_dir_all(fixture.mirror());
    }

    #[tokio::test]
    async fn refused_keeper_sends_release_slots_for_every_cohort() {
        let fixture = KeeperFixture::new(240);
        let mut client = Client::new(&["p/a", "p/b"], &[]);
        client.plans = vec!["ra", "rb"];
        client.catalog = Ok(vec![("read", &["code.read/v1"])]);
        for _ in 0..8 {
            client
                .send_errors
                .get_mut()
                .unwrap()
                .push_back(crate::client::ClientError::refused(
                    "fetch_unavailable",
                    "provider magic-context refused the fetch: invalid_request",
                ));
        }
        let client = Arc::new(client);
        let (outcome, failure_class, error, tokens) = fixture.run(&client).await;
        assert_eq!(outcome, "failed", "{error:?}");
        assert_eq!(failure_class.as_deref(), Some("model"));
        assert!(error.unwrap().contains("fetch_unavailable"));
        assert_eq!(tokens, 0);
        assert_eq!(
            client.sends.lock().unwrap().len(),
            8,
            "two routes for each of four cohorts"
        );
        fixture.db.with_connection(|conn| {
            let state: (i64, i64, i64, i64, i64) = conn.query_row(
                "SELECT (SELECT count(*) FROM keeper_sessions WHERE status='closed' AND facts_json='[]'),
                        (SELECT count(*) FROM keeper_daily_slots),
                        (SELECT COALESCE(sum(charged_count),0) FROM keeper_daily_slot_counts),
                        (SELECT count(*) FROM keeper_verdicts),
                        (SELECT count(*) FROM keeper_session_memories WHERE shown=1 OR reserved=1)",
                [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            ).unwrap();
            assert_eq!(state, (4, 0, 0, 0, 0), "closed, charged rows, charged count, verdicts, shown or reserved");
        });
        assert!(fixture.mirror().join("main").is_dir());
        let _ = std::fs::remove_dir_all(fixture.mirror());
    }

    /// The reads that show a session its memories take long in a large store.
    /// They must not hold the connection that every chat waits for.
    pub async fn a_keepers_long_reads_leave_the_shared_connection_free(
        refusal: crate::client::ClientError,
    ) {
        use std::sync::mpsc::channel;
        const WAIT: Duration = Duration::from_secs(60);

        let fixture = KeeperFixture::new(240);
        let mut client = Client::new(&["p/a"], &[]);
        client.plans = vec!["ra"];
        client.catalog = Ok(vec![("read", &["code.read/v1"])]);
        client.send_errors.get_mut().unwrap().push_back(refusal);
        let mut pause = fixture.db.pause_next_search_read();
        let db = fixture.db.clone();
        let other = std::thread::spawn(move || {
            for read in ["the night's choice", "the chats", "the session's memories"] {
                pause.reached.recv_timeout(WAIT).expect(read);
                let (done, answered) = channel();
                let shared = db.clone();
                std::thread::spawn(move || {
                    shared.with_connection(|_| ());
                    let _ = done.send(());
                });
                answered.recv_timeout(WAIT).expect(read);
                let next = db.pause_next_search_read();
                pause.release.send(()).unwrap();
                pause = next;
            }
        });
        let _ = fixture.run(&Arc::new(client)).await;
        other.join().expect("a read held the shared connection");
        let _ = std::fs::remove_dir_all(fixture.mirror());
    }

    pub async fn a_keeper_whose_spending_approval_changed_waits_for_its_next_night(
        refusal: crate::client::ClientError,
    ) {
        let fixture = KeeperFixture::new(240);
        let mut client = Client::new(&["p/a", "p/b"], &[]);
        client.plans = vec!["ra", "rb"];
        client.catalog = Ok(vec![("read", &["code.read/v1"])]);
        client.send_errors.get_mut().unwrap().push_back(refusal);
        let client = Arc::new(client);
        let (outcome, failure_class, error, _) = fixture.run(&client).await;
        assert_eq!(outcome, "waiting", "{error:?}");
        assert_eq!(failure_class, None);
        assert_eq!(error, Some(crate::summary::placement::task_error_text()));
        assert_eq!(client.sends.lock().unwrap().len(), 1, "no other model");
        let (schedule, wait_until): (String, i64) = fixture.db.with_connection(|conn| {
            conn.query_row(
                "SELECT (SELECT schedule FROM dream_schedules WHERE task LIKE '%:keeper'),
                        (SELECT json_extract(batches_json, '$[#-1].wait_until')
                           FROM dream_task_runs ORDER BY id DESC LIMIT 1)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        });
        assert_eq!(cron::next_due(&schedule, now_ms()), Some(wait_until));
        let _ = std::fs::remove_dir_all(fixture.mirror());
    }

    /// A run that panics, or fails before its session is finalized, leaves
    /// that session recorded as started, and a project has at most one such
    /// session. It is ended with its run, so the next run judges the memories
    /// that are left.
    #[tokio::test]
    async fn a_keeper_run_that_panicked_or_failed_leaves_the_keeper_free_for_the_next_one() {
        for panics in [true, false] {
            keeper_is_free_after(panics).await;
        }
    }

    async fn keeper_is_free_after(panics: bool) {
        let mut fixture = KeeperFixture::new(240);
        fixture.engine = Arc::new(
            Engine::new("keeper", crate::dreamer::tasks())
                .with_leases(crate::dreamer::lease_double::SampleLeases::granting())
                .with_keeper_settings(|| Some(Settings::default())),
        );
        let root = crate::dreamer::git_path::canonicalize_for_git(fixture._dir.path()).unwrap();
        fixture.engine.see_project(
            &fixture.db,
            &fixture.project,
            root.to_str().unwrap(),
            Arc::new(crate::memory_profile::bundled_swe().unwrap()),
            &fixture.settings,
            now_ms(),
        );
        // Another project's session is not this run's to end.
        assert!(fixture.engine.start(&fixture.db, now_ms()));
        fixture.db.with_connection(|conn| {
            conn.execute_batch(
                "INSERT INTO keeper_passes (run_id,project_id,pass_date,project_folder)
                    VALUES ('other','other-project','2026-12-10','/other');
                 INSERT INTO keeper_sessions (run_id,session_index,status) VALUES ('other',0,'started');",
            )
            .unwrap();
        });
        let mut ends = vec![if panics {
            Ends::Panics
        } else {
            Ends::Reply("done")
        }];
        ends.extend(std::iter::repeat_n(Ends::Reply("done"), 3));
        if !panics {
            // The run no longer finds the session it started under its folder.
            fixture.db.with_connection(|conn| {
                conn.execute_batch(
                    "CREATE TEMP TABLE folders AS SELECT '' AS folder;
                     CREATE TEMP TRIGGER lose_folder AFTER UPDATE OF status ON keeper_sessions
                       WHEN NEW.status='started' BEGIN
                       UPDATE folders SET folder=
                         (SELECT project_folder FROM keeper_passes WHERE run_id=NEW.run_id);
                       UPDATE keeper_passes SET project_folder='/lost' WHERE run_id=NEW.run_id;
                     END;",
                )
                .unwrap();
            });
        }
        let mut client = Client::new(&["p/a"], &ends);
        client.plans = vec!["ra", "rb"];
        client.catalog = Ok(vec![("read", &["code.read/v1"])]);
        let client = Arc::new(client);
        let started = |run: &str| -> i64 {
            fixture.db.with_connection(|conn| {
                conn.query_row(
                    "SELECT count(*) FROM keeper_sessions WHERE status='started' AND run_id LIKE ?1",
                    [run],
                    |row| row.get(0),
                )
                .unwrap()
            })
        };
        let (outcome, _, error, _) = fixture.run(&client).await;
        assert_eq!(outcome, "failed");
        assert_eq!(error.as_deref() == Some("the run panicked"), panics);
        assert_eq!(client.sends.lock().unwrap().len(), 1);
        assert_eq!((started("%"), started("other")), (1, 1));
        if !panics {
            fixture.db.with_connection(|conn| {
                conn.execute_batch(
                    "DROP TRIGGER lose_folder;
                     UPDATE keeper_passes SET project_folder=(SELECT folder FROM folders)
                       WHERE project_folder='/lost';",
                )
                .unwrap();
            });
        }

        let (_, _, error, _) = fixture.run(&client).await;
        let _ = std::fs::remove_dir_all(fixture.mirror());
        assert_eq!(client.sends.lock().unwrap().len(), 4, "{error:?}");
        assert_eq!(started("%"), 1);
    }

    /// A pass that will run no session copies none of the project's files:
    /// here every memory was judged and waits for its next look, and in the
    /// second fixture nothing on the computer can read the files.
    #[tokio::test]
    async fn a_pass_without_a_session_copies_no_files() {
        let fixture = KeeperFixture::new(3);
        fixture.db.with_connection(|conn| {
            conn.execute(
                "INSERT INTO keeper_memory_state(memory_id,project_id,next_look_date,interval_days,
                     last_verdict,last_confidence,last_revision,watched_files_json)
                 SELECT id,owner_id,'9999-01-01',14,'keep',90,revision,'[]' FROM memories",
                [],
            )
            .unwrap()
        });
        let mut client = Client::new(&["p/a"], &[]);
        client.catalog = Ok(vec![("read", &["code.read/v1"])]);
        let (outcome, _, error, _) = fixture.run(&Arc::new(client)).await;
        assert_eq!(outcome, "nothing_to_do", "{error:?}");
        assert_eq!(
            error.as_deref(),
            Some("there are no memories ready for keeper review")
        );
        assert!(!fixture.mirror().exists());

        let fixture = KeeperFixture::new(3);
        let client = Arc::new(Client::new(&["p/a"], &[]));
        let (outcome, _, error, _) = fixture.run(&client).await;
        assert_eq!(outcome, "skipped", "{error:?}");
        assert!(!fixture.mirror().exists());
        let state: (String, i64) = fixture.db.with_connection(|conn| {
            conn.query_row(
                "SELECT (SELECT group_concat(status) FROM keeper_passes),
                        (SELECT count(*) FROM keeper_session_memories WHERE reserved=1)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
        });
        assert_eq!(state, ("closed".into(), 0));
    }

    /// The review takes the categories of the project's own pack. Without a
    /// tool that reads the files a pass with memories to look at is skipped.
    #[tokio::test]
    async fn a_pass_reviews_the_categories_of_the_projects_own_pack() {
        for (category, expected) in [
            ("test.desk:places", "skipped"),
            ("swe:architecture", "nothing_to_do"),
        ] {
            let fixture = KeeperFixture::new(3);
            fixture.db.with_connection(|conn| {
                conn.execute("UPDATE memories SET category=?1", [category])
                    .unwrap()
            });
            fixture.engine.see_project(
                &fixture.db,
                &fixture.project,
                fixture._dir.path().to_str().unwrap(),
                Arc::new(crate::memory_profile::desk_tests::desk_with_keeper()),
                &fixture.settings,
                now_ms(),
            );
            let client = Arc::new(Client::new(&["p/a"], &[]));
            let (outcome, _, error, _) = fixture.run(&client).await;
            assert_eq!(outcome, expected, "{category}: {error:?}");
        }
    }

    /// A pass whose copy fails leaves no plan: a reserved memory would wait
    /// for a session that never comes.
    #[tokio::test]
    async fn a_pass_whose_copy_fails_plans_nothing() {
        let fixture = KeeperFixture::new(3);
        let mirror = fixture.mirror();
        std::fs::create_dir_all(mirror.parent().unwrap()).unwrap();
        std::fs::write(&mirror, "not a folder").unwrap();
        let mut client = Client::new(&["p/a"], &[]);
        client.catalog = Ok(vec![("read", &["code.read/v1"])]);
        let client = Arc::new(client);
        let (outcome, _, error, _) = fixture.run(&client).await;
        std::fs::remove_file(&mirror).unwrap();
        assert_eq!(outcome, "failed", "{error:?}");
        assert!(
            error.unwrap().contains("not a real directory"),
            "the copy failed"
        );
        assert!(client.sends.lock().unwrap().is_empty());
        let passes: i64 = fixture.db.with_connection(|conn| {
            conn.query_row("SELECT count(*) FROM keeper_passes", [], |row| row.get(0))
                .unwrap()
        });
        assert_eq!(passes, 0);
    }

    #[tokio::test]
    async fn keeper_records_nothing_to_do_when_the_daily_review_budget_is_spent() {
        let fixture = KeeperFixture::new(1);
        let date = local_date(now_ms());
        fixture.db.with_connection(|conn| {
            // Charge other memories, so the eligible memory is held back only by the limit.
            // Cover midnight between setting up the store and opening the pass.
            for date in [date, date.succ_opt().unwrap()] {
                conn.execute(
                    "INSERT INTO keeper_daily_slots(project_id,pass_date,memory_id)
                     SELECT ?1,?2,CAST(value AS INTEGER)+2 FROM json_each(?3)",
                    params![
                        fixture.project,
                        date.to_string(),
                        serde_json::to_string(&(0..240).collect::<Vec<_>>()).unwrap()
                    ],
                )
                .unwrap();
            }
        });
        let client = Arc::new(Client::new(&[], &[]));
        let (outcome, failure_class, error, tokens) = fixture.run(&client).await;
        assert_eq!(outcome, "nothing_to_do", "{error:?}");
        assert_eq!(failure_class, None);
        let (pass_date, charged): (String, i64) = fixture.db.with_connection(|conn| {
            conn.query_row(
                "SELECT pass_date, charged_count FROM keeper_passes
                 JOIN keeper_daily_slot_counts USING (project_id, pass_date)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        });
        assert_eq!(charged, 240);
        assert_eq!(
            error,
            Some(format!(
                "the keeper's review budget for {pass_date} is already spent"
            ))
        );
        assert_eq!(tokens, 0);
        assert!(client.sends.lock().unwrap().is_empty());
        assert!(client.selects.lock().unwrap().is_empty());
        assert!(!fixture.mirror().exists(), "no files were copied");
    }

    fn assert_keeper_projects(settings: Settings, expected: &[&str]) {
        let staging = crate::memory_levels::agent_staging_key("agent_0000000000000002");
        let candidates = [
            "first",
            "second",
            "outside",
            staging.as_str(),
            crate::memory_levels::SUMMARY_ONLY_STAGE_KEY,
        ];
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let engine = Engine::new("keeper", crate::dreamer::tasks());
        let profile = Arc::new(crate::memory_profile::bundled_swe().unwrap());
        let now = at(10, 0);
        for project in candidates {
            engine.see_project(
                &db,
                project,
                dir.path().to_str().unwrap(),
                profile.clone(),
                &settings,
                now,
            );
        }
        let scheduled: Vec<String> = db.with_connection(|conn| {
            conn.prepare(
                "SELECT owner_id FROM dream_schedules
                 WHERE task = 'swe:keeper' AND next_due_at IS NOT NULL ORDER BY owner_id",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
        });
        assert_eq!(scheduled, expected, "scheduled keeper projects");

        let live_settings = settings.clone();
        let live = Engine::new("keeper", crate::dreamer::tasks())
            .with_keeper_settings(move || Some(live_settings.clone()));
        for project in candidates {
            let eligible = expected.contains(&project);
            assert_eq!(
                engine.keeper_listed(project, &settings),
                eligible,
                "fallback: {project}"
            );
            assert_eq!(
                live.keeper_listed(project, &Settings::default()),
                eligible,
                "live: {project}"
            );
        }
    }

    #[test]
    fn absent_keeper_projects_follow_the_dreamer() {
        assert_keeper_projects(Settings::default(), &["first", "outside", "second"]);
        assert_keeper_projects(
            Settings {
                projects: Some(["first".into(), "second".into()].into()),
                ..Settings::default()
            },
            &["first", "second"],
        );
    }

    #[test]
    fn listed_keeper_projects_intersect_the_dreamer_list() {
        assert_keeper_projects(
            Settings {
                projects: Some(["first".into(), "second".into()].into()),
                keeper_projects: Some(vec!["first".into(), "outside".into()]),
                ..Settings::default()
            },
            &["first"],
        );
    }

    #[test]
    fn keeper_apply_min_confidence_reads_live_or_falls_back() {
        let live = Engine::new("keeper", crate::dreamer::tasks()).with_keeper_settings(|| {
            Some(Settings {
                apply_min_confidence: 101,
                ..Settings::default()
            })
        });
        // A live view wins over the scheduled snapshot, so an edit applies
        // without a restart.
        assert_eq!(
            live.keeper_apply_min_confidence(&Settings {
                apply_min_confidence: 95,
                ..Settings::default()
            }),
            101
        );
        assert_eq!(live.keeper_apply_min_confidence(&Settings::default()), 101);
        // Without a live view the scheduled snapshot decides.
        let plain = Engine::new("keeper", crate::dreamer::tasks());
        assert_eq!(
            plain.keeper_apply_min_confidence(&Settings {
                apply_min_confidence: 95,
                ..Settings::default()
            }),
            95
        );
        assert_eq!(plain.keeper_apply_min_confidence(&Settings::default()), 90);
    }

    #[test]
    fn empty_keeper_projects_disable_the_keeper() {
        assert_keeper_projects(
            Settings {
                keeper_projects: Some(vec![]),
                ..Settings::default()
            },
            &[],
        );
    }

    #[test]
    fn keeper_disabled_does_not_change_other_tasks_startup_or_due_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings {
            keeper_projects: Some(vec![]),
            ..Settings::default()
        };
        let other_tasks = crate::dreamer::tasks()
            .into_iter()
            .filter(|task| task.kind() != KIND)
            .collect();
        let old = Engine::new("plain", other_tasks);
        let live_settings = settings.clone();
        let current = Engine::new("keeper", crate::dreamer::tasks())
            .with_keeper_settings(move || Some(live_settings.clone()));
        let profile = Arc::new(crate::memory_profile::bundled_swe().unwrap());
        let now = at(10, 0);
        let capture = |engine: &Engine, name: &str| {
            let db = ContextDb::create_for_tests(&dir.path().join(name)).unwrap();
            assert!(engine.start(&db, now));
            engine.see_project(
                &db,
                "p",
                dir.path().to_str().unwrap(),
                profile.clone(),
                &settings,
                now,
            );
            db.with_connection(|conn| store::due(conn, at(10, 12)).unwrap())
        };
        let plain = capture(&old, "plain.db");
        assert!(!plain.is_empty(), "the fixture must run some other tasks");
        assert_eq!(capture(&current, "keeper.db"), plain);
    }

    #[test]
    fn a_listed_project_without_a_keeper_task_gets_no_keeper_schedule() {
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let engine = Engine::new("keeper", crate::dreamer::tasks());
        let settings = Settings {
            keeper_projects: Some(vec!["coding".into(), "older-pack".into()]),
            ..Settings::default()
        };
        let now = at(10, 0);
        for (project, profile) in [
            ("coding", crate::memory_profile::bundled_swe().unwrap()),
            ("older-pack", crate::memory_profile::legacy_swe()),
        ] {
            engine.see_project(
                &db,
                project,
                dir.path().to_str().unwrap(),
                Arc::new(profile),
                &settings,
                now,
            );
        }
        db.with_connection(|conn| {
            let mut query = conn
                .prepare("SELECT owner_id FROM dream_schedules WHERE task = 'swe:keeper'")
                .unwrap();
            let projects: Vec<String> = query
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(projects, ["coding"]);
        });
    }

    #[test]
    fn a_wake_after_midnight_uses_the_stored_date_until_the_next_cron_slot() {
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let mut due = store::Due {
            owner: OwnerKey::project("p"),
            task: "swe:keeper".into(),
            schedule: "0 2 * * *".into(),
            next_due_at: at(10, 23),
            failures: 0,
            watermark: None,
        };
        let first = db
            .with_connection(|conn| {
                store::start_run(conn, &due.owner, &due.task, KIND, "test", at(10, 2))
            })
            .unwrap();
        let pass = PassDate::open(&db, &due, first, "/stored/project", at(10, 2)).unwrap();
        session::reserve(&db, &pass.run, "p", &pass.folder, pass.date, [1]).unwrap();
        let resumed = PassDate::open(&db, &due, first + 1, "/stored/project", at(11, 0)).unwrap();
        assert!(resumed.resume);
        assert_eq!(
            (resumed.run, resumed.folder, resumed.date),
            (pass.run.clone(), pass.folder, pass.date)
        );
        let moved = PassDate::open(&db, &due, first + 2, "/other/project", at(11, 0)).unwrap();
        assert!(
            !moved.resume,
            "a retry must not reopen an old registered folder"
        );
        assert_eq!(moved.folder, std::path::PathBuf::from("/other/project"));
        assert!(session::planned(&db, &pass.run).unwrap().is_empty());
        due.next_due_at = at(11, 2);
        let next = PassDate::open(&db, &due, first + 3, "/other/project", at(11, 2)).unwrap();
        assert!(!next.resume);
        assert_eq!(next.date, local_date(at(11, 2)));
    }

    /// Which memories the saved verdicts may change is up to the project's
    /// pack, and the pack is known only once the project was seen.
    #[test]
    fn startup_applies_saved_keeper_verdicts_once_the_projects_pack_is_known() {
        use crate::memory_profile::{bundled_swe, desk_tests, legacy_swe};
        const PLACES: &str = "test.desk:places";
        const CODING: &str = "swe:architecture";
        for (enabled, category, pack, status, applied) in [
            (true, CODING, bundled_swe().unwrap(), "finalized", true),
            (
                true,
                PLACES,
                desk_tests::desk_with_keeper(),
                "finalized",
                true,
            ),
            (
                true,
                "test.desk:people",
                desk_tests::desk_with_keeper(),
                "finalized",
                false,
            ),
            // Without a keeper task the pack has no review.
            (true, CODING, legacy_swe(), "closed", false),
            (false, CODING, bundled_swe().unwrap(), "closed", false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
            let now = at(10, 4);
            db.with_connection(|conn| conn.execute_batch(
                "INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,
                   source_type,revision,first_seen_at,created_at,updated_at,last_seen_at)
                 VALUES (1,'project','p','swe:architecture','ARCHITECTURE','use the adapter','adapter','historian',1,1,1,1,1);
                 INSERT INTO keeper_passes (run_id,project_id,pass_date,project_folder) VALUES ('old','p','2026-12-10','/no-project-setup');
                 INSERT INTO keeper_sessions (run_id,session_index,status) VALUES ('old',0,'started');
                 INSERT INTO keeper_session_memories (run_id,session_index,memory_id,revision,position,shown) VALUES ('old',0,1,1,0,1);
                 INSERT INTO keeper_verdicts (run_id,session_index,memory_id,verdict_json,route_json) VALUES ('old',0,1,
                   '{\"id\":1,\"verdict\":\"keep\",\"confidence\":95,\"note\":\"still valid\",\"evidence\":[]}', '{}');"
            )).unwrap();
            db.with_connection(|conn| {
                conn.execute("UPDATE memories SET category=?1", [category])
                    .unwrap()
            });
            let engine =
                Engine::new("keeper", crate::dreamer::tasks()).with_keeper_settings(move || {
                    Some(Settings {
                        keeper_projects: Some(
                            enabled.then(|| "p".to_owned()).into_iter().collect(),
                        ),
                        ..Settings::default()
                    })
                });
            assert!(engine.start(&db, now));
            let state = || -> (String, Option<i64>) {
                db.with_connection(|conn| {
                    conn.query_row(
                        "SELECT status, (SELECT verified_at FROM memories WHERE id=1)
                           FROM keeper_sessions",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .unwrap()
                })
            };
            let waits = if enabled { "started" } else { "closed" };
            assert_eq!(state(), (waits.into(), None), "{category}");
            engine.see_project(
                &db,
                "p",
                dir.path().to_str().unwrap(),
                Arc::new(pack),
                &Settings::default(),
                now,
            );
            assert!(engine.start(&db, now));
            assert_eq!(
                state(),
                (status.into(), applied.then_some(now)),
                "{category}"
            );
            assert!(engine.recovery.lock().unwrap().waiting.is_empty());
        }
    }

    /// A saved session that can't be ended keeps its own project's keeper from
    /// running and nothing else.
    #[test]
    fn a_keeper_session_that_cannot_be_ended_stops_no_other_project() {
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let now = at(10, 4);
        db.with_connection(|conn| {
            conn.execute_batch(
                "INSERT INTO keeper_passes (run_id,project_id,pass_date,project_folder)
                   VALUES ('a','broken','1 is no date','/none'), ('b','sound','2026-12-10','/none');
                 INSERT INTO keeper_sessions (run_id,session_index,status)
                   VALUES ('a',0,'started'), ('b',0,'started');",
            )
        })
        .unwrap();
        let engine =
            Engine::new("keeper", crate::dreamer::tasks()).with_keeper_settings(move || {
                Some(Settings {
                    keeper_projects: Some(["broken".to_owned(), "sound".to_owned()].into()),
                    ..Settings::default()
                })
            });
        assert!(engine.start(&db, now));
        for project in ["broken", "sound"] {
            engine.see_project(
                &db,
                project,
                dir.path().to_str().unwrap(),
                Arc::new(crate::memory_profile::bundled_swe().unwrap()),
                &Settings::default(),
                now,
            );
        }
        let status = || {
            db.with_connection(|conn| {
                conn.prepare("SELECT status FROM keeper_sessions ORDER BY run_id")
                    .unwrap()
                    .query_map([], |row| row.get::<_, String>(0))
                    .unwrap()
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap()
        };
        assert!(engine.start(&db, now));
        assert_eq!(status(), ["started", "finalized"]);
        // It is tried again each round.
        db.with_connection(|conn| {
            conn.execute(
                "UPDATE keeper_passes SET pass_date='2026-12-09' WHERE run_id='a'",
                [],
            )
        })
        .unwrap();
        assert!(engine.start(&db, now));
        assert_eq!(status(), ["finalized", "finalized"]);
    }

    /// The project got another pack before the restart, so a private memory of
    /// the earlier one is none of its keeper's.
    #[test]
    fn startup_drops_private_verdicts_without_reading_evidence_or_delaying_selection() {
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let now = at(10, 4);
        db.with_connection(|conn| conn.execute_batch(
            "INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,
               source_type,revision,first_seen_at,created_at,updated_at,last_seen_at,sensitive)
             VALUES (1,'project','p','swe:architecture','ARCHITECTURE','private memory','private',
                     'historian',1,1,1,1,1,1),
                    (2,'project','p','test.desk:places','PLACES','public memory','public',
                     'historian',1,1,1,1,1,0);
             INSERT INTO keeper_passes (run_id,project_id,pass_date,project_folder)
                VALUES ('old','p','2026-12-10','/no-project-setup');
             INSERT INTO keeper_sessions (run_id,session_index,status) VALUES ('old',0,'started');
             INSERT INTO keeper_session_memories (run_id,session_index,memory_id,revision,position,shown)
                VALUES ('old',0,1,1,0,1),('old',0,2,1,1,1);
             INSERT INTO keeper_verdicts (run_id,session_index,memory_id,verdict_json,route_json)
                VALUES ('old',0,1,'private payload must never be parsed','{}'),
                       ('old',0,2,'{\"id\":2,\"verdict\":\"keep\",\"confidence\":95,\"note\":\"still valid\",\"evidence\":[]}', '{}');"
        )).unwrap();
        let engine = Engine::new("keeper", crate::dreamer::tasks()).with_keeper_settings(|| {
            Some(Settings {
                keeper_projects: Some(vec!["p".into()]),
                ..Settings::default()
            })
        });
        engine.see_project(
            &db,
            "p",
            dir.path().to_str().unwrap(),
            Arc::new(crate::memory_profile::desk_tests::desk_with_keeper()),
            &Settings::default(),
            now,
        );
        assert!(engine.start(&db, now));
        db.with_connection(|conn| {
            let actual: (String, i64, i64, Option<i64>, Option<i64>) = conn
                .query_row(
                    "SELECT status, (SELECT count(*) FROM keeper_verdicts WHERE memory_id=1),
                        (SELECT count(*) FROM keeper_list_items),
                        (SELECT verified_at FROM memories WHERE id=1),
                        (SELECT verified_at FROM memories WHERE id=2)
                 FROM keeper_sessions",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .unwrap();
            assert_eq!(actual, ("finalized".into(), 0, 0, None, Some(now)));
        });
        let profile = crate::memory_profile::bundled_swe().unwrap();
        let checked = crate::memory_profile::visibility::Reader::for_profile(&profile);
        let lines = Lines {
            live: vec![],
            shown: vec![crate::dreamer::tasks::keeper::lines::Line {
                name: "main".into(),
                worktree: dir.path().into(),
                commit: "fixture".into(),
            }],
        };
        let next = select::choose_and_plan(
            &db,
            &select::Night {
                run: "next",
                project: "p",
                date: local_date(at(11, 2)),
                folder: dir.path(),
                now: at(11, 2),
                lines: &lines,
                reader: &checked,
                categories: gate::coding_categories(),
            },
        )
        .unwrap();
        assert_eq!(next[0].ids, [1]);
    }

    #[tokio::test]
    async fn an_empty_keeper_pass_yields_a_reask_on_the_next_tick_with_no_model_call() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
        let engine = Arc::new(Engine::new("keeper", Vec::new()));
        let settings = Settings {
            keeper_projects: Some(vec!["p".into()]),
            ..Settings::default()
        };
        let client = Arc::new(Client::new(&[], &[]));
        assert!(engine.start(&db, at(17, 1)));
        db.with_connection(|conn| {
            conn.execute_batch(
                "INSERT INTO keeper_proposals(proposal_id,project_id,memory_id,memory_revision,
                 verdict_kind,payload_json,evidence_json) VALUES (19,'p',1,1,'retire','{}','{}');
             INSERT INTO keeper_list_items(project_id,pass_date,kind,payload_json)
                 VALUES ('p','2026-12-10','proposal','{\"id\":1,\"proposal_id\":19}');",
            )
        })
        .unwrap();
        daily_list::seal(&db, "p", local_date(at(10, 2)), true).unwrap();
        for day in [17, 18] {
            let now = at(day, 2);
            let date = local_date(now);
            let run = format!("empty-{day}");
            let lines = Lines {
                live: Vec::new(),
                shown: Vec::new(),
            };
            assert!(select::choose_and_plan(
                &db,
                &select::Night {
                    run: &run,
                    project: "p",
                    folder: dir.path(),
                    date,
                    now,
                    lines: &lines,
                    reader: &Default::default(),
                    categories: gate::coding_categories(),
                }
            )
            .unwrap()
            .is_empty());
            finish_pass(&db, &run).unwrap();
            engine.tick(&db, &client, &settings, now);
            let event = db
                .with_connection(|conn| daily_list::by_key(conn, &format!("p:{date}")))
                .unwrap();
            if day == 17 {
                let event = event.expect("the proposal is due on its seventh day");
                let body: serde_json::Value = serde_json::from_str(&event.body).unwrap();
                assert_eq!(body["proposals"][0]["proposal_id"], 19);
                assert_eq!(body["changes"], json!([]));
                assert_eq!(body["could_not_decide"], json!([]));
            } else {
                assert!(event.is_none());
            }
        }
        assert!(client.asked.lock().unwrap().is_empty());
        assert!(client.selects.lock().unwrap().is_empty());
        assert!(client.sends.lock().unwrap().is_empty());
    }
}
