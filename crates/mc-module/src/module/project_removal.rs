//! Module entry points for reviewing and acting on Entorhinal removals.

use super::*;

impl<C: RunnerClient + Router> Module<C> {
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
        use crate::app_read::project_removal::{local, receipt};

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
            loop {
                tokio::select! {
                    _ = wake.notified() => {}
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
                let round = async {
                    let computer = bus.box_id().await.map_err(|error| error.to_string())?;
                    module.reconcile_project_removal_computer(&computer)?;
                    for receipt in receipt::read_list(client.as_ref(), None).await? {
                        let (local_db, local_receipt, computer) =
                            (db.clone(), receipt.clone(), computer.clone());
                        let issuer = computer.clone();
                        let sharing = module.inner.sharing.clone();
                        tokio::task::spawn_blocking(move || {
                            local::apply_with_sharing(
                                &local_db,
                                &local_receipt,
                                &computer,
                                crate::memory_writes::now_ms(),
                                || sharing.get() == crate::replica::sharing::State::On,
                            )
                        })
                        .await
                        .map_err(|error| error.to_string())?
                        .map_err(|error| error.to_string())?;
                        module
                            .erase_reviewed_project_chats(&db, &receipt, &issuer)
                            .await?;
                    }
                    Ok::<_, String>(())
                }
                .await;
                if let Err(error) = round {
                    tracing::warn!(%error, "ck-mc: project removal catch-up did not finish");
                    tokio::time::sleep(entorhinal_changes::RETRY_FIRST).await;
                    wake.notify_one();
                }
            }
        });
        Some((watch, task))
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
