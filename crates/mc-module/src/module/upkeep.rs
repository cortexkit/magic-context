//! Project and workspace upkeep rounds and the active-project set they run for.

use super::*;

use std::path::Path;

impl<C: RunnerClient + Router + Send + Sync + 'static> Module<C> {
    /// One upkeep round: the workspace and agent memories, then each project with a Setup
    /// or notice in the last hour. Returns only the project reports.
    pub async fn run_upkeep(&self) -> Vec<(String, crate::upkeep::Report)> {
        let Some(db) = self.inner.db.clone() else {
            return Vec::new();
        };
        // Workspace facts can outlive every session in their source project,
        // and a workspace head's own memories have none. Use only the user's
        // settings; a project overlay can tune its own embedding requests,
        // but must not apply to other projects' facts.
        let user = self.inner.config.resolve(None, "", 0);
        let workspace_embedded = crate::upkeep::run_workspace(&db, &user).await;
        if workspace_embedded > 0 {
            tracing::info!(
                embedded_count = %workspace_embedded,
                "ck-mc: upkeep embedded workspace memories"
            );
        }
        let now = now_ms();
        let projects: Vec<(String, String)> = {
            let mut active = self.inner.active_projects.lock().expect("active projects");
            active.retain(|_, (_, seen)| now - *seen <= crate::upkeep::PROJECT_TTL_MS);
            let mut projects: Vec<_> = active
                .iter()
                .map(|(id, (root, _))| (id.clone(), root.clone()))
                .collect();
            projects.sort();
            projects
        };
        let mut reports = Vec::new();
        for (id, root) in projects {
            // Upkeep reads no per-model setting, so no model is named.
            let settings = self
                .inner
                .config
                .resolve_for_project(Some(&root), Some(&id), "", 0);
            let plan = crate::upkeep::Plan::from_settings(&settings);
            // Only sessions registered in this process belong to this upkeep
            // scope. After a restart their persisted summaries wait until the
            // session registers again; a harness name alone never proves ownership.
            // A session a move holds is skipped: its rows are being moved.
            let owned = || {
                self.inner
                    .session_projects
                    .lock()
                    .expect("session projects")
                    .iter()
                    .filter(|(key, project)| {
                        project.id == id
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
            let report = crate::upkeep::run_project_scoped(
                &db,
                &id,
                Path::new(&root),
                &plan,
                &now_ms,
                &owned,
            )
            .await;
            if report != crate::upkeep::Report::default() {
                tracing::info!(project = %id, ?report, "ck-mc: upkeep finished for a project");
            }
            reports.push((id, report));
        }
        reports
    }

    /// Run upkeep every [`crate::upkeep::INTERVAL`], the first time after a
    /// short quiet period. Without `mc.db` there is nothing to keep up.
    pub fn spawn_upkeep(&self) {
        let Some(path) = self.inner.db.as_ref().map(|db| db.path.clone()) else {
            return;
        };
        crate::upkeep::cjk_reindex::spawn(path.clone());
        crate::upkeep::summary_fts::spawn(path.clone());
        crate::summary::two_pass::stored_text::spawn(
            path.clone(),
            std::sync::Arc::clone(&self.inner.journal),
        );
        let module = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(crate::upkeep::BOOT_QUIET).await;
            let mut stalled = crate::move_in::stalled::Warnings::default();
            let mut fts_done = false;
            loop {
                stalled
                    .check(path.clone(), now_ms(), std::time::Instant::now)
                    .await;
                if let Some(db) = module.inner.db.clone() {
                    // Idle stores must forget expired reviews even when no
                    // operator asks for another review or for status.
                    fts_done = tokio::task::spawn_blocking(move || {
                        let done = fts_done
                            || crate::search::messages::row_map::cleanup::run(
                                &db.path,
                                &db.message_index,
                            )
                            .unwrap_or(false);
                        let _ = db.with_connection(|conn| {
                            crate::app_read::project_removal::sweep(conn, now_ms())
                        });
                        if let Err(error) =
                            crate::summary::two_pass::turn_two::release_unclaimed(&db)
                        {
                            tracing::warn!(%error, "ck-mc: turn two: could not release the facts of old saved replies; the next upkeep round tries again");
                        }
                        done
                    })
                    .await
                    .unwrap_or(fts_done);
                }
                module.run_upkeep().await;
                tokio::time::sleep(crate::upkeep::INTERVAL).await;
            }
        });
    }

    /// Mark the session's project active now.
    pub(super) fn touch(&self, session: &SessionRef) {
        let project = self
            .inner
            .session_projects
            .lock()
            .expect("session projects")
            .get(session)
            .cloned();
        if let Some(project) = project {
            self.inner
                .active_projects
                .lock()
                .expect("active projects")
                .insert(project.id, (project.root, now_ms()));
        }
    }
}
