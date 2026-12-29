use super::*;

pub struct DuePacks {
    pub projects: BTreeSet<String>,
    pub scheduled: BTreeSet<String>,
    pub recently_used: BTreeSet<String>,
}

pub const RECENT_CHAT_MS: i64 = 14 * 24 * 60 * 60_000;

impl Engine {
    pub(super) fn carrier_for(&self, due: &store::Due) -> Option<(String, Project)> {
        match due.owner.level.as_str() {
            "project" => self
                .projects
                .lock()
                .expect("dreamer projects")
                .get(&due.owner.owner_id)
                .cloned()
                .map(|project| (due.owner.owner_id.clone(), project)),
            "global" => self.global.lock().expect("dreamer global owner").clone(),
            "workspace" => self.workspace_carrier(&due.owner.owner_id, Some(&due.task)),
            _ => None,
        }
    }

    /// Settings changes can move a schedule into or out of this round. They
    /// need not fetch the pack: each due send still requires a carrier
    /// whose pack record was read for this round.
    pub fn due_packs(
        &self,
        db: &ContextDb,
        settings: &Settings,
        now: i64,
    ) -> rusqlite::Result<DuePacks> {
        let changed: Vec<_> = self
            .projects
            .lock()
            .expect("dreamer projects")
            .iter()
            .filter(|(_, seen)| &seen.settings != settings)
            .map(|(id, seen)| (id.clone(), seen.clone()))
            .collect();
        for (id, seen) in changed {
            self.see_project(db, &id, &seen.root, seen.profile, settings, now);
        }
        let (due, schedules, mut recently_used) = db.with_connection(|conn| {
            let due = store::due(conn, now)?;
            let schedules: BTreeSet<(String, String, String)> = conn
                .prepare("SELECT level, owner_id, task FROM dream_schedules")?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let recently_used =
                store::recently_used_projects(conn, now.saturating_sub(RECENT_CHAT_MS))?;
            Ok::<_, rusqlite::Error>((due, schedules, recently_used))
        })?;
        // The module can know an otherwise active project has only personal
        // chats. Such a project must not supply a managed nightly carrier.
        recently_used.retain(|project| settings.runs_for(project));
        let scheduled = schedules
            .iter()
            .filter(|(level, ..)| level == "project")
            .map(|(_, owner, _)| owner.clone())
            .collect();
        let running = self.running.lock().expect("dreamer runs").clone();
        let mut projects = BTreeSet::new();
        // A retry needs its carrier's pack checked just like a cron slot.
        // Preview it without moving the timer before the pack has answered.
        let retries = self.route_retry_candidates(db, now);
        for slot in due
            .into_iter()
            .chain(retries.into_iter().map(|wait| wait.slot))
        {
            if running.contains_key(&slot.owner) {
                continue;
            }
            if slot.owner.level == "project" {
                projects.insert(slot.owner.owner_id);
            } else if let Some((id, _)) = self.carrier_for(&slot) {
                projects.insert(id);
            }
        }
        for (id, seen, workspace) in self.once_projects() {
            let owner = OwnerKey::project(&id);
            if running.contains_key(&owner)
                || running.contains_key(&OwnerKey::workspace(&workspace))
                || folder_missing(&seen.root).is_some()
            {
                continue;
            }
            if self
                .declarations(&seen.profile)
                .into_iter()
                .any(|declaration| {
                    self.is_once(declaration)
                        && self.once_ready(db, &owner, &workspace, declaration, now)
                })
            {
                projects.insert(id);
            }
        }
        // A workspace needs its first schedule even if it has no due row
        // yet. Once the schedules exist, their due slots choose the carrier.
        let workspaces: BTreeSet<_> = self
            .workspaces
            .lock()
            .expect("dreamer workspaces")
            .values()
            .cloned()
            .collect();
        for workspace in workspaces {
            let Some((id, carrier)) = self.workspace_carrier(&workspace, None) else {
                continue;
            };
            if self
                .declarations(&carrier.profile)
                .into_iter()
                .any(|declaration| {
                    let task = declaration["id"].as_str().unwrap_or_default();
                    self.is_workspace(declaration)
                        && !schedules.contains(&(
                            "workspace".into(),
                            workspace.clone(),
                            task.into(),
                        ))
                })
            {
                projects.insert(id);
            }
        }
        Ok(DuePacks {
            projects,
            scheduled,
            recently_used,
        })
    }

    pub(super) fn once_projects(&self) -> Vec<(String, Project, String)> {
        let projects = self.projects.lock().expect("dreamer projects");
        let workspaces = self.workspaces.lock().expect("dreamer workspaces");
        projects
            .iter()
            .filter_map(|(id, project)| {
                Some((id.clone(), project.clone(), workspaces.get(id)?.clone()))
            })
            .collect()
    }

    pub(super) fn once_ready(
        &self,
        db: &ContextDb,
        owner: &OwnerKey,
        workspace: &str,
        declaration: &Value,
        now: i64,
    ) -> bool {
        let task = declaration["id"].as_str().unwrap_or_default();
        let kind = declaration["kind"].as_str().unwrap_or_default();
        match db.with_connection(|conn| store::once_record(conn, owner, task)) {
            Ok(record) if once_retry_at(&record, workspace).is_some_and(|at| at <= now) => {}
            Ok(_) => return false,
            Err(error) => {
                tracing::warn!(target: "mc_module::dreamer::engine::pack_round", %task, project = %owner.owner_id, %error, "ck-mc: dreamer: reading the task's record for the project failed");
                return false;
            }
        }
        let after = self.task(kind).map_or(&[][..], |task| task.after());
        match db.with_connection(|conn| {
            after.iter().try_fold(true, |ready, kind| {
                Ok::<_, rusqlite::Error>(ready && store::has_run(conn, owner, kind)?)
            })
        }) {
            Ok(ready) => ready,
            Err(error) => {
                tracing::warn!(target: "mc_module::dreamer::engine::pack_round", %task, project = %owner.owner_id, %error, "ck-mc: dreamer: reading the project's earlier runs for the task failed");
                false
            }
        }
    }

    pub fn forget_pack_folder(&self, project: &str) {
        self.see_workspace(project, None);
        self.refused
            .lock()
            .expect("dreamer refused projects")
            .remove(project);
    }
}
