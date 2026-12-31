//! Project and workspace upkeep rounds and the active-project set they run for.

use super::*;

use crate::upkeep::{self, MemoryReport, Report, VectorWork};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use tokio::sync::Notify;
use tokio::time::{sleep_until, Instant};

const CATCH_UP_PAUSE: Duration = Duration::from_secs(10);
const SETUP_COALESCE: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(super) struct WakeProjects {
    projects: Mutex<FirstProjects>,
    ready: Notify,
}

#[derive(Default)]
struct FirstProjects {
    // Unlike the active set, this lasts for the whole process. Notices and a
    // project returning after its TTL must not start another quick round.
    seen: HashSet<String>,
    pending: BTreeSet<String>,
}

#[derive(Default)]
struct FullRound {
    workspace: MemoryReport,
    local_workspace: bool,
    projects: Vec<ProjectRound>,
}

struct ProjectRound {
    id: String,
    report: Report,
    local: bool,
}

struct CatchUp {
    started: Instant,
    next: Instant,
    vectors: usize,
    work: VectorWork,
}

// None is the workspace/agent memory lane, which has no project id.
#[derive(Default)]
struct CatchUps(BTreeMap<Option<String>, CatchUp>);

impl CatchUps {
    fn record(&mut self, id: Option<String>, start: Instant, count: usize, work: VectorWork) {
        use std::collections::btree_map::Entry;

        let project = id
            .as_deref()
            .unwrap_or("workspace and agent memories")
            .to_owned();
        match self.0.entry(id) {
            Entry::Vacant(slot) if work.any() => {
                tracing::info!(%project, embedded_count = %count,
                    elapsed_ms = %start.elapsed().as_millis(), "ck-mc: vector catch-up started");
                slot.insert(CatchUp {
                    started: start,
                    next: Instant::now() + CATCH_UP_PAUSE,
                    vectors: count,
                    work,
                });
            }
            Entry::Occupied(mut slot) => {
                let entry = slot.get_mut();
                entry.vectors += count;
                if work.any() {
                    entry.next = Instant::now() + CATCH_UP_PAUSE;
                    entry.work = work;
                } else {
                    let entry = slot.remove();
                    tracing::info!(%project, embedded_count = %entry.vectors,
                        elapsed_ms = %entry.started.elapsed().as_millis(), "ck-mc: vector catch-up finished");
                }
            }
            Entry::Vacant(_) => {}
        }
    }

    fn next(&self) -> Option<(&Option<String>, &CatchUp)> {
        self.0.iter().min_by_key(|(_, entry)| entry.next)
    }
}

impl ProjectRound {
    fn record(self, catch_ups: &mut CatchUps, start: Instant) {
        let (count, work) = if self.local {
            (
                self.report.memories_embedded + self.report.chunks_embedded,
                VectorWork::pending(&self.report),
            )
        } else {
            (0, VectorWork::default())
        };
        catch_ups.record(Some(self.id), start, count, work);
    }
}

impl<C: RunnerClient + Router + Send + Sync + 'static> Module<C> {
    /// One upkeep round: the workspace and agent memories, then the memories of
    /// each project with a Setup or notice in the last hour, then their chats
    /// and commits. Returns only the project reports.
    pub async fn run_upkeep(&self) -> Vec<(String, Report)> {
        self.full_vector_and_git_round()
            .await
            .projects
            .into_iter()
            .map(|round| (round.id, round.report))
            .collect()
    }

    async fn workspace_round(&self, db: &ContextDb, full: bool) -> (MemoryReport, bool) {
        // Workspace facts can outlive every session in their source project,
        // and a workspace head's own memories have none. Use only the user's
        // settings; a project overlay must not apply to other projects' facts.
        let user = self.inner.config.resolve(None, "", 0);
        let local = upkeep::is_local_engine(user.embedding.as_ref());
        let report = upkeep::run_workspace_report(db, &user, full).await;
        if full && report.embedded > 0 {
            tracing::info!(embedded_count = %report.embedded, "ck-mc: upkeep embedded workspace memories");
        }
        (report, local)
    }

    async fn full_vector_and_git_round(&self) -> FullRound {
        let Some(db) = self.inner.db.clone() else {
            return FullRound::default();
        };
        crate::personal::projects::refresh_unchecked(
            &self.inner.project_checks,
            &db,
            self.inner.client.as_ref(),
        )
        .await;
        let (workspace, local_workspace) = self.workspace_round(&db, true).await;
        let now = now_ms();
        let projects: Vec<(String, String)> = {
            let mut active = self.inner.active_projects.lock().expect("active projects");
            active.retain(|_, (_, seen)| now - *seen <= upkeep::PROJECT_TTL_MS);
            let mut wakes = self
                .inner
                .upkeep_wake
                .projects
                .lock()
                .expect("upkeep wake projects");
            // These projects already have a seat in this round. A Setup
            // after the snapshot remains pending for the vector-only round.
            wakes.pending.retain(|id| !active.contains_key(id));
            // Where somebody works now comes first: on a computer that embeds
            // slowly the last project waits long.
            let mut projects: Vec<_> = active
                .iter()
                .map(|(id, (root, seen))| (std::cmp::Reverse(*seen), id.clone(), root.clone()))
                .collect();
            projects.sort();
            projects
                .into_iter()
                .map(|(_, id, root)| (id, root))
                .collect()
        };
        // Finding a memory by meaning is worth more than finding an old chat,
        // so no project's memories wait for another one's history.
        let mut memories = Vec::new();
        for (id, root) in &projects {
            memories.push(self.memory_round(&db, id, root).await);
        }
        let mut reports = Vec::new();
        for ((id, root), memories) in projects.into_iter().zip(memories) {
            let (mut report, local) = self.project_round(&db, &id, &root, None).await;
            report.count_memories(&memories);
            if report != Report::default() {
                tracing::info!(project = %id, ?report, "ck-mc: upkeep finished for a project");
            }
            reports.push(ProjectRound { id, report, local });
        }
        FullRound {
            workspace,
            local_workspace,
            projects: reports,
        }
    }

    /// What the project's upkeep does now, and whether it is a personal one.
    fn project_plan(&self, db: &ContextDb, id: &str, root: &str) -> (upkeep::Plan, bool) {
        // Upkeep reads no per-model setting, so no model is named.
        let held = db
            .with_connection(|conn| crate::personal::projects::held(conn, id))
            .unwrap_or(true);
        let personal = held || self.personal_projects().contains(id);
        let settings = if personal {
            self.inner.config.resolve_personal(Some(root), "", 0)
        } else {
            self.inner
                .config
                .resolve_for_project(Some(root), Some(id), "", 0)
        };
        (upkeep::Plan::from_settings(&settings), personal)
    }

    async fn memory_round(&self, db: &ContextDb, id: &str, root: &str) -> MemoryReport {
        let (plan, _) = self.project_plan(db, id, root);
        upkeep::run_project_memories(db, id, &plan).await
    }

    /// The project's vectors `work` names, or without it, its history: the
    /// chats' vectors and the commits.
    async fn project_round(
        &self,
        db: &ContextDb,
        id: &str,
        root: &str,
        work: Option<VectorWork>,
    ) -> (Report, bool) {
        let (plan, personal) = self.project_plan(db, id, root);
        let local = upkeep::is_local_engine(plan.embedding.as_ref());
        // Only sessions registered in this process belong to this upkeep
        // scope. After a restart their persisted summaries wait until the
        // session registers again; a harness name alone never proves ownership.
        // A session a move holds is skipped: its rows are being moved.
        let owned = || {
            let setups = self.inner.set_up.lock().expect("setup sessions");
            self.inner
                .session_projects
                .lock()
                .expect("session projects")
                .iter()
                .filter(|(key, project)| {
                    project.id == id
                        && (personal || !setups.get(*key).is_some_and(|setup| setup.personal))
                        && self
                            .inner
                            .journal
                            .gate()
                            .check_any_runner(&key.harness, &key.session)
                            .is_ok()
                })
                .map(|(key, _)| (key.harness.clone(), key.session.clone()))
                .collect()
        };
        let report = match work {
            None => {
                upkeep::run_project_history(db, id, Path::new(root), &plan, &now_ms, &owned).await
            }
            Some(work) => upkeep::run_project_vectors(db, id, &plan, &now_ms, &owned, work).await,
        };
        (report, local)
    }

    /// Run upkeep every [`crate::upkeep::INTERVAL`], the first time after a
    /// short quiet period. Without `mc.db` there is nothing to keep up.
    pub fn spawn_upkeep(&self) {
        let Some(db) = self.inner.db.clone() else {
            return;
        };
        let path = db.path.clone();
        crate::upkeep::cjk_reindex::spawn(path.clone());
        crate::upkeep::summary_fts::spawn(path.clone());
        crate::summary::two_pass::stored_text::spawn(
            path.clone(),
            std::sync::Arc::clone(&self.inner.journal),
        );
        let module = self.clone();
        tokio::spawn(async move { module.upkeep_loop(db).await });
    }

    async fn upkeep_loop(&self, db: Arc<ContextDb>) {
        let mut full_at = Instant::now() + upkeep::BOOT_QUIET;
        let mut wake_at = None;
        let mut stalled = crate::move_in::stalled::Warnings::default();
        let mut fts_done = false;
        let mut catch_ups = CatchUps::default();
        let wakes = &self.inner.upkeep_wake;
        sleep_until(full_at).await;
        // Keep one task even when several scopes need vectors. Each embedding
        // request is awaited before submitting the next, so a query sharing
        // the engine never has a queue of upkeep batches ahead of it.
        loop {
            let now = Instant::now();
            // Quick rounds never reset the full deadline or do its upkeep.
            if now >= full_at {
                stalled
                    .check(db.path.clone(), now_ms(), std::time::Instant::now)
                    .await;
                fts_done = housekeeping(db.clone(), fts_done).await;
                let full = self.full_vector_and_git_round().await;
                full_at = Instant::now() + upkeep::INTERVAL;
                if full.local_workspace {
                    catch_ups.record(
                        None,
                        now,
                        full.workspace.embedded,
                        workspace_work(&full.workspace),
                    );
                } else {
                    catch_ups.record(None, now, 0, VectorWork::default());
                }
                for project in full.projects {
                    project.record(&mut catch_ups, now);
                }
                continue;
            }
            if wake_at.is_some_and(|at| at <= now) {
                let id = wakes
                    .projects
                    .lock()
                    .expect("upkeep wake projects")
                    .pending
                    .pop_first();
                if let Some(id) = id {
                    self.quick_project_round(&db, id, VectorWork::ALL, &mut catch_ups)
                        .await;
                    continue;
                }
                wake_at = None;
            }
            let mut next = wake_at.map_or(full_at, |wake| full_at.min(wake));
            if let Some((id, entry)) = catch_ups.next() {
                if entry.next <= now {
                    let work = entry.work;
                    match id.clone() {
                        Some(id) => {
                            self.quick_project_round(&db, id, work, &mut catch_ups)
                                .await
                        }
                        None => {
                            let (report, _) = self.workspace_round(&db, false).await;
                            catch_ups.record(None, now, report.embedded, workspace_work(&report));
                        }
                    }
                    continue;
                }
                next = next.min(entry.next);
            }
            tokio::select! {
                () = sleep_until(next) => {},
                () = wakes.ready.notified(), if wake_at.is_none() => {
                    if !wakes.projects.lock().expect("upkeep wake projects").pending.is_empty() {
                        // Keep one fixed window so new Setups can join without
                        // pushing the first project's work farther into the future.
                        wake_at = Some(Instant::now() + SETUP_COALESCE);
                    }
                }
            }
        }
    }

    async fn quick_project_round(
        &self,
        db: &ContextDb,
        id: String,
        work: VectorWork,
        catch_ups: &mut CatchUps,
    ) {
        let start = Instant::now();
        let root = self
            .inner
            .active_projects
            .lock()
            .expect("active projects")
            .get(&id)
            .filter(|(_, seen)| now_ms() - *seen <= upkeep::PROJECT_TTL_MS)
            .map(|(root, _)| root.clone());
        let (report, local) = match root {
            Some(root) => self.project_round(db, &id, &root, Some(work)).await,
            None => (Report::default(), false),
        };
        ProjectRound { id, report, local }.record(catch_ups, start);
    }

    /// Mark the session's project active now.
    pub(super) fn touch(&self, session: &SessionRef, setup: bool) {
        let project = self
            .inner
            .session_projects
            .lock()
            .expect("session projects")
            .get(session)
            .cloned();
        if let Some(project) = project {
            let mut active = self.inner.active_projects.lock().expect("active projects");
            if setup {
                let wakes = &self.inner.upkeep_wake;
                let mut projects = wakes.projects.lock().expect("upkeep wake projects");
                if projects.seen.insert(project.id.clone()) {
                    projects.pending.insert(project.id.clone());
                    wakes.ready.notify_one();
                }
            }
            active.insert(project.id, (project.root, now_ms()));
        }
    }
}

fn workspace_work(report: &MemoryReport) -> VectorWork {
    VectorWork {
        memories: report.backlog(),
        chunks: false,
    }
}

async fn housekeeping(db: Arc<ContextDb>, fts_done: bool) -> bool {
    // Idle stores must forget expired reviews even when no operator asks for
    // another review or for status.
    tokio::task::spawn_blocking(move || {
        let done = fts_done
            || crate::search::messages::row_map::cleanup::run(&db.path, &db.message_index)
                .unwrap_or(false);
        let _ = db.with_connection(|conn| crate::app_read::project_removal::sweep(conn, now_ms()));
        if let Err(error) = crate::summary::two_pass::turn_two::release_unclaimed(&db) {
            tracing::warn!(%error, "ck-mc: turn two: could not release the facts of old saved replies; the next upkeep round tries again");
        }
        done
    })
    .await
    .unwrap_or(fts_done)
}

#[cfg(test)]
mod tests;
