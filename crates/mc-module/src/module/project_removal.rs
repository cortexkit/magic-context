//! Module entry points for reviewing and acting on Entorhinal removals.

use super::chat_erase::ProjectChatFailureKind;
use super::*;
use crate::app_read::project_removal::{leftovers, local, receipt};
use std::collections::HashSet;

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum RemovalFailure {
    Sqlite(i32),
    Store(std::mem::Discriminant<rusqlite::Error>),
    Chat(ProjectChatFailureKind),
    Worker,
    Round,
}

impl From<&rusqlite::Error> for RemovalFailure {
    fn from(error: &rusqlite::Error) -> Self {
        match error {
            rusqlite::Error::SqliteFailure(code, _) => Self::Sqlite(code.extended_code),
            other => Self::Store(std::mem::discriminant(other)),
        }
    }
}

#[derive(Default)]
pub(super) struct RemovalFailures {
    seen: HashSet<(String, String, RemovalFailure)>,
    retry: bool,
}

impl RemovalFailures {
    fn record(
        &mut self,
        removal_id: &str,
        group: &str,
        kind: RemovalFailure,
        error: impl std::fmt::Display,
    ) {
        self.retry = true;
        if self
            .seen
            .insert((removal_id.to_owned(), group.to_owned(), kind))
        {
            tracing::warn!(%removal_id, %group, %error, "ck-mc: project removal catch-up did not finish");
        }
    }
}

impl<C: RunnerClient + Router> Module<C> {
    pub(crate) fn has_local_leftovers(&self, computer: &str, request_id: &str) -> bool {
        self.inner.db.as_ref().is_some_and(|db| {
            leftovers::load(db, computer, request_id).is_ok_and(|job| job.is_some())
        })
    }

    pub(crate) async fn project_removal_read(
        &self,
        request: crate::app_read::project_removal::Request,
        computer: String,
        receipt: Option<crate::app_read::project_removal::Receipt>,
        now: i64,
    ) -> Result<Value, cortexkit_role_compaction::wire::Refusal> {
        use crate::app_read::{
            error,
            project_removal::{self, Request},
        };
        let unavailable = || error("store_unavailable", "The memory store could not be read.");
        let db = self.inner.db.clone().ok_or_else(unavailable)?;
        let store = self.inner.store.as_ref().map(|store| store.path.clone());
        let sharing = self.inner.sharing.get();
        tokio::task::spawn_blocking(move || match request {
            Request::Review(project) => {
                project_removal::review(&db, store.as_deref(), &project, &computer, sharing, now)
            }
            Request::Status(removal_id) => {
                project_removal::status(&db, &removal_id, &computer, receipt, now)
            }
        })
        .await
        .map_err(|_| unavailable())?
    }

    #[cfg(test)]
    pub(crate) fn set_test_removal_sharing(&self, state: crate::replica::sharing::State) {
        self.inner.sharing.set(state);
    }

    /// Catch up with committed removals, then run again when Entorhinal
    /// publishes a new marker. One task serializes all rounds on this store.
    pub fn spawn_project_removal(
        &self,
        bus: Arc<crate::bus::Bus>,
    ) -> Option<(MarkerTask, tokio::task::JoinHandle<()>)> {
        let db = self.inner.db.clone()?;
        let client = self.inner.client.clone();
        let module = self.clone();
        let wake = Arc::new(tokio::sync::Notify::new());
        let watch = entorhinal_changes::spawn_marker(
            bus.clone(),
            Arc::new(entorhinal_changes::WatchState::for_marker(
                "project removal receipts are read again",
            )),
            receipt::MARKER,
            {
                let wake = wake.clone();
                move || wake.notify_one()
            },
        );
        wake.notify_one();
        let mut sharing_changes = module.inner.sharing.subscribe();
        let task = tokio::spawn(async move {
            let mut failures = RemovalFailures::default();
            loop {
                tokio::select! {
                    _ = wake.notified() => {}
                    _ = module.inner.project_leftovers_wake.notified() => {}
                    changed = sharing_changes.changed() => {
                        if changed.is_err() { break; }
                        if *sharing_changes.borrow_and_update() != crate::replica::sharing::State::On {
                            continue;
                        }
                        let pending = db.with_connection(|conn| conn.query_row(
                            "SELECT EXISTS(SELECT 1 FROM project_removal_groups
                             WHERE scope = 'all_computers' AND state IN ('pending', 'deleting'))",
                            [], |row| row.get::<_, bool>(0),
                        ));
                        if matches!(pending, Ok(false)) { continue; }
                    }
                }
                failures.retry = false;
                let round = async {
                    let computer = bus.box_id().await.map_err(|error| error.to_string())?;
                    module.reconcile_project_removal_computer(&computer)?;
                    module
                        .resume_project_leftovers(&computer, &mut failures)
                        .await;
                    let receipts = receipt::read_list(client.as_ref(), None).await?;
                    module
                        .apply_project_removal_receipts(&db, receipts, &computer, &mut failures)
                        .await;
                    Ok::<_, String>(())
                }
                .await;
                if let Err(error) = round {
                    failures.record("", "", RemovalFailure::Round, error);
                }
                if failures.retry {
                    tokio::time::sleep(entorhinal_changes::RETRY_FIRST).await;
                    wake.notify_one();
                }
            }
        });
        Some((watch, task))
    }

    pub(crate) async fn lock_project_leftovers(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.inner.project_leftovers_apply.lock().await
    }

    pub(crate) fn wake_project_leftovers(&self) {
        self.inner.project_leftovers_wake.notify_one();
    }

    pub(super) async fn resume_project_leftovers(
        &self,
        computer: &str,
        failures: &mut RemovalFailures,
    ) {
        let Some(db) = &self.inner.db else {
            return;
        };
        let _apply = self.lock_project_leftovers().await;
        let jobs = match leftovers::unfinished(db, computer) {
            Ok(jobs) => jobs,
            Err(error) => {
                failures.record("", "", (&error).into(), error);
                return;
            }
        };
        for mut job in jobs {
            self.drive_leftovers(db, &mut job, true, failures).await;
        }
    }

    #[cfg(test)]
    pub(crate) async fn test_removal_round(&self, computer: &str, receipts: Vec<receipt::Receipt>) {
        let db = self.inner.db.as_ref().unwrap();
        let mut failures = RemovalFailures::default();
        self.reconcile_project_removal_computer(computer).unwrap();
        self.resume_project_leftovers(computer, &mut failures).await;
        self.apply_project_removal_receipts(db, receipts, computer, &mut failures)
            .await;
    }

    /// Run one attempt without asking for approval again. A new process must
    /// first establish that the project has not returned since the approval.
    async fn drive_leftovers(
        &self,
        db: &Arc<crate::context_db::ContextDb>,
        job: &mut leftovers::Job,
        recheck: bool,
        failures: &mut RemovalFailures,
    ) {
        if job.state() != leftovers::State::Running {
            return;
        }
        let stop = if recheck {
            match leftovers::project_exists(self.inner.client.as_ref(), job.removal().project).await
            {
                Some(exists) => exists,
                None => {
                    failures.retry = true;
                    return;
                }
            }
        } else {
            false
        };

        if !stop {
            let db_for_worker = db.clone();
            let issuer = job.computer().to_owned();
            let request = job.request_id().to_owned();
            let outcome = tokio::task::spawn_blocking(move || {
                let job = leftovers::load(&db_for_worker, &issuer, &request)?
                    .ok_or(rusqlite::Error::InvalidQuery)?;
                job.apply(&db_for_worker)
            })
            .await;
            let id = job.removal().id;
            match outcome {
                Ok(Ok(groups)) => {
                    for local::GroupFailure { group, error } in groups {
                        failures.record(id, &group, (&error).into(), error);
                    }
                }
                Ok(Err(error)) => failures.record(id, "", (&error).into(), error),
                Err(error) => failures.record(id, "", RemovalFailure::Worker, error),
            }
            if let Err(errors) = self
                .erase_reviewed_project_chats(db, job.removal(), job.computer())
                .await
            {
                for error in errors {
                    failures.record(id, "chats", RemovalFailure::Chat(error.kind), error.detail);
                }
            }
        }
        match leftovers::update(db, job, stop, None, crate::memory_writes::now_ms()) {
            Ok(release) => {
                for session in release {
                    self.journal().gate().release_erasing(&session);
                }
            }
            Err(error) => failures.record(job.removal().id, "", (&error).into(), error),
        }
    }

    pub(crate) async fn apply_project_leftovers(
        &self,
        db: &Arc<crate::context_db::ContextDb>,
        job: &mut leftovers::Job,
        recheck: bool,
    ) {
        let mut failures = RemovalFailures::default();
        self.drive_leftovers(db, job, recheck, &mut failures).await;
        if failures.retry {
            self.wake_project_leftovers();
        }
    }

    pub(super) async fn apply_project_removal_receipts(
        &self,
        db: &Arc<crate::context_db::ContextDb>,
        receipts: Vec<receipt::Receipt>,
        computer: &str,
        failures: &mut RemovalFailures,
    ) {
        for receipt in receipts {
            let (local_db, local_receipt, issuer) =
                (db.clone(), receipt.clone(), computer.to_owned());
            let sharing = self.inner.sharing.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                local::apply_with_sharing(
                    &local_db,
                    &local_receipt,
                    &issuer,
                    crate::memory_writes::now_ms(),
                    || sharing.get() == crate::replica::sharing::State::On,
                )
            })
            .await;
            let id = &receipt.removal_id;
            match outcome {
                Ok(Ok(groups)) => {
                    for local::GroupFailure { group, error } in groups {
                        failures.record(id, &group, (&error).into(), error);
                    }
                }
                Ok(Err(error)) => failures.record(id, "", (&error).into(), error),
                Err(error) => failures.record(id, "", RemovalFailure::Worker, error),
            }
            if let Err(errors) = self
                .erase_reviewed_project_chats(db, &receipt, computer)
                .await
            {
                for error in errors {
                    failures.record(id, "chats", RemovalFailure::Chat(error.kind), error.detail);
                }
            }
        }
    }

    /// Discard work copied from another computer before releasing its chat holds.
    pub fn reconcile_project_removal_computer(&self, computer: &str) -> Result<(), String> {
        use crate::app_read::project_removal::local::discard_foreign;
        let Some(db) = &self.inner.db else {
            return Ok(());
        };
        for session in discard_foreign(db, computer).map_err(|error| error.to_string())? {
            self.journal().gate().release_erasing(&session);
        }
        Ok(())
    }
}
