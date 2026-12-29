use super::*;

#[derive(Default)]
pub(super) struct Registry {
    answer: Option<Result<Arc<RegisteredRoots>, String>>,
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fixture: bool,
}

pub(super) enum TaskRoots {
    One(String),
    Docs(Vec<String>),
}

/// Work already done at earlier roots of one run, so docs share a budget
/// and no two roots use the same child identifier.
#[derive(Default)]
pub(super) struct RootProgress {
    pub input: u64,
    pub output: u64,
    pub batches: usize,
}

impl TaskRoots {
    pub(super) fn check_evidence(&self, declaration: &Value) -> Result<(), SkipReason> {
        match self {
            Self::One(root) => check_folder(root, declaration),
            Self::Docs(_) => Ok(()),
        }
    }

    pub(super) async fn reader<C: RunnerClient>(
        &self,
        client: &C,
        kind: &str,
        declaration: &Value,
    ) -> Result<Option<crate::dreamer::plan::Reader>, SkipReason> {
        self.check_evidence(declaration)?;
        match self {
            Self::One(root) => reader_for(client, kind, root).await,
            Self::Docs(_) => Ok(None),
        }
    }
}

fn check_folder(root: &str, declaration: &Value) -> Result<(), SkipReason> {
    folder_missing(root)
        .or_else(|| missing_evidence(declaration, root))
        .map_or(Ok(()), Err)
}

impl Registry {
    pub(super) fn replace(&mut self, answer: Result<Arc<RegisteredRoots>, String>) {
        self.answer = Some(answer);
    }

    pub(super) fn answered(&self) -> Option<Arc<RegisteredRoots>> {
        self.answer.as_ref()?.as_ref().ok().cloned()
    }

    pub(super) fn select(
        &self,
        project: &str,
        kind: &str,
        runner_folder: &str,
    ) -> Result<TaskRoots, SkipReason> {
        if !demand(kind).is_some_and(|demand| demand.reads_code) {
            return Ok(TaskRoots::One(runner_folder.to_owned()));
        }
        match &self.answer {
            Some(answer) => Self::approved(answer, project, kind),
            #[cfg(any(test, feature = "test-support"))]
            None if self.fixture => Ok(TaskRoots::One(runner_folder.to_owned())),
            None => Err(SkipReason::new(
                SkipKind::FolderListUnavailable,
                "Fonsos and Projects has not listed registered folders yet",
            )),
        }
    }

    fn approved(
        answer: &Result<Arc<RegisteredRoots>, String>,
        project: &str,
        kind: &str,
    ) -> Result<TaskRoots, SkipReason> {
        let roots = answer
            .as_ref()
            .map_err(|why| SkipReason::new(SkipKind::FolderListUnavailable, why.clone()))?
            .for_project(project);
        if kind == tasks::maintain_docs::KIND && !roots.is_empty() {
            return Ok(TaskRoots::Docs(roots.to_vec()));
        }
        match roots {
            [root] => Ok(TaskRoots::One(root.clone())),
            [] => Err(SkipReason::new(SkipKind::NoApprovedFolder, "this project has no approved folders")),
            _ => Err(SkipReason::new(SkipKind::MultipleFolders { count: roots.len(), task: kind.into() }, format!(
                "this project has {} approved folders; {kind} runs only for projects with one approved folder",
                roots.len()
            ))),
        }
    }
}

impl Engine {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_for_roots<C: RunnerClient + Router>(
        self: &Arc<Self>,
        db: &Arc<ContextDb>,
        client: &C,
        settings: &Settings,
        due: &store::Due,
        carrier: &str,
        kind: &str,
        declaration: &Value,
        roots: &TaskRoots,
        profile: &Profile,
        run_id: i64,
        workspace: Option<&WorkspaceMembers>,
        locks: &[OwnerKey],
        reader: Option<&crate::dreamer::plan::Reader>,
        leases: &[Lease],
    ) -> RunEnd {
        if let Some(hold) = own_app_tools_hold(client, kind) {
            return hold;
        }
        let folders = match roots {
            TaskRoots::One(root) => {
                let sources = self
                    .chat_sources
                    .lock()
                    .expect("dreamer chat sources")
                    .clone();
                let progress = RootProgress::default();
                let work = self.run_task(
                    db,
                    client,
                    settings,
                    due,
                    carrier,
                    kind,
                    declaration,
                    root,
                    profile,
                    run_id,
                    workspace,
                    locks,
                    reader,
                    leases,
                    &progress,
                );
                let end = match sources {
                    Some(sources) => {
                        crate::dreamer::chat_filter::READ_SOURCES
                            .scope(sources, work)
                            .await
                    }
                    None => work.await,
                };
                log_run_skip(run_id, due, &end);
                return end;
            }
            TaskRoots::Docs(folders) => folders,
        };
        let mut end = RunEnd::default();
        let mut stopped = None;
        for root in folders {
            let progress = RootProgress {
                input: end.input_tokens,
                output: end.output_tokens,
                batches: end.batches.len(),
            };
            let evidence = match &stopped {
                Some(reason) => Err(SkipReason::new(
                    SkipKind::FolderRunStopped,
                    format!("the run stopped before this folder: {reason}"),
                )),
                None => match check_folder(root, declaration) {
                    Ok(()) => reader_for(client, kind, root).await,
                    Err(reason) => Err(reason),
                },
            };
            let folder_end = match evidence {
                Ok(reader) => {
                    self.run_task(
                        db,
                        client,
                        settings,
                        due,
                        carrier,
                        kind,
                        declaration,
                        root,
                        profile,
                        run_id,
                        workspace,
                        locks,
                        reader.as_ref(),
                        leases,
                        &progress,
                    )
                    .await
                }
                Err(reason) => {
                    let mut folder = RunEnd::default();
                    folder.skip(reason);
                    folder
                }
            };
            if matches!(
                folder_end.outcome.as_str(),
                "waiting"
                    | "lock_lost"
                    | "lease_lost"
                    | "handed_back"
                    | "budget_stopped"
                    | "pack_changed"
            ) {
                stopped = Some(
                    folder_end
                        .error
                        .clone()
                        .unwrap_or_else(|| folder_end.outcome.clone()),
                );
            }
            record_folder_end(&mut end, folder_end, due, run_id, root);
        }
        end
    }

    pub(super) fn task_roots(
        &self,
        project: &str,
        kind: &str,
        runner_folder: &str,
    ) -> Result<TaskRoots, SkipReason> {
        if self.project_only {
            // Text tasks run in the chat's own folder. Tool tasks stop
            // before model selection, so they need no registered checkout.
            return Ok(TaskRoots::One(runner_folder.to_owned()));
        }
        self.roots
            .lock()
            .expect("dreamer roots")
            .select(project, kind, runner_folder)
    }
}

fn record_folder_end(
    end: &mut RunEnd,
    mut folder: RunEnd,
    due: &store::Due,
    run_id: i64,
    root: &str,
) {
    tracing::info!(
        target: "mc_module::dreamer::engine::roots",
        %run_id,
        project = %due.owner.owner_id,
        %root,
        outcome = %folder.outcome,
        reason = %folder.skip_reason.as_ref().map(|reason| reason.technical.as_str()).or(folder.error.as_deref()).unwrap_or_default(),
        "ck-mc: dreamer: docs maintenance ended for a registered folder"
    );
    let has_wait_time = folder
        .batches
        .iter()
        .any(|batch| batch["wait_until"].is_i64());
    end.batches.append(&mut folder.batches);
    end.batches.push(json!({
        "root": root,
        "outcome": folder.outcome,
        "error": folder.recorded_error().as_deref(),
    }));
    end.input_tokens += folder.input_tokens;
    end.output_tokens += folder.output_tokens;
    end.proposed += folder.proposed;
    end.applied += folder.applied;
    end.dropped.append(&mut folder.dropped);
    // A folder's failure must not hide an account wait or a lost lock.
    // Ordinary successes still count even when another folder had no work.
    let priority = |outcome: &str| match outcome {
        "" => 0,
        "skipped" => 1,
        "nothing_to_do" => 2,
        "applied" => 3,
        "failed" => 4,
        _ => 5,
    };
    let folder_priority = priority(&folder.outcome);
    let run_priority = priority(&end.outcome);
    if folder_priority > run_priority {
        end.pre_admission_route_wait =
            folder.outcome == "waiting" && folder.pre_admission_route_wait;
        end.outcome = folder.outcome;
        end.failure_class = folder.failure_class;
        end.error = folder.error;
        end.skip_reason = folder.skip_reason;
    } else if folder_priority == run_priority || has_wait_time {
        // The retry time comes from the last wait in the journal. Do not use
        // the winning outcome's provenance if another folder supplied the time.
        end.pre_admission_route_wait = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each docs run that waits carries on the budget of every run before it,
    /// though the record of its folders follows the record of its wait.
    #[test]
    fn docs_runs_that_wait_twice_keep_the_first_runs_spend() {
        const START: i64 = 1_800_000_000_000;
        let mut conn = ContextDb::fresh_in_memory();
        let owner = OwnerKey::project("test");
        let task = "test:maintain-docs";
        let kind = tasks::maintain_docs::KIND;
        store::ensure_schedule(&conn, &owner, task, "0 5 * * *", START).unwrap();
        store::due_at(&conn, &owner, task, START).unwrap();
        let mut at = START;
        let mut prior = None;
        for tokens in [20, 5] {
            let due = store::schedule_of(&conn, &owner, task).unwrap().unwrap();
            let run = restart::start_run(&mut conn, &due, kind, "swe", at, "holder", 1).unwrap();
            let reset = at + 60_000;
            let mut end = RunEnd::default();
            let waited = RunEnd {
                outcome: "waiting".into(),
                input_tokens: tokens,
                batches: vec![json!({"wait_until": reset, "resumed_run": prior})],
                ..RunEnd::default()
            };
            let skipped = RunEnd {
                outcome: "skipped".into(),
                ..RunEnd::default()
            };
            record_folder_end(&mut end, waited, &due, run, "/first");
            record_folder_end(&mut end, skipped, &due, run, "/second");
            let wait = Settled::Waiting {
                until: reset,
                reason: "full".into(),
            };
            store::finish_slot(&mut conn, &due, run, &end, &wait, at, "holder").unwrap();
            prior = Some(run);
            at = reset;
        }
        let due = store::schedule_of(&conn, &owner, task).unwrap().unwrap();
        let third = restart::start_run(&mut conn, &due, kind, "swe", at, "holder", 1).unwrap();
        assert_eq!(
            store::resumed_budget(&conn, &due, third).unwrap().carry,
            prior.map(|run| (run, 25))
        );
    }

    #[test]
    fn route_retry_provenance_requires_an_unambiguous_winning_folder() {
        let due = store::Due {
            owner: OwnerKey::project("test"),
            task: "test:maintain-docs".into(),
            schedule: "0 12 * * *".into(),
            next_due_at: 1,
            failures: 0,
            watermark: None,
        };
        let wait = |pre_admission_route_wait| RunEnd {
            outcome: "waiting".into(),
            error: Some(run::NO_AVAILABLE_MODEL.into()),
            pre_admission_route_wait,
            ..RunEnd::default()
        };
        let mut end = RunEnd::default();
        record_folder_end(&mut end, wait(true), &due, 1, "/first");
        record_folder_end(
            &mut end,
            RunEnd {
                outcome: "skipped".into(),
                ..RunEnd::default()
            },
            &due,
            1,
            "/skipped",
        );
        assert!(end.pre_admission_route_wait);
        record_folder_end(
            &mut end,
            RunEnd {
                outcome: "failed".into(),
                batches: vec![json!({"wait_until": 100})],
                ..RunEnd::default()
            },
            &due,
            1,
            "/failed",
        );
        assert!(!end.pre_admission_route_wait);
        for (first, second) in [(false, true), (true, false), (true, true)] {
            let mut end = RunEnd::default();
            record_folder_end(&mut end, wait(first), &due, 1, "/first");
            record_folder_end(&mut end, wait(second), &due, 1, "/second");
            assert_eq!(end.outcome, "waiting");
            assert_eq!(end.error.as_deref(), Some(run::NO_AVAILABLE_MODEL));
            assert!(
                !end.pre_admission_route_wait,
                "ambiguous waits: {first}, {second}"
            );
        }
    }
}
