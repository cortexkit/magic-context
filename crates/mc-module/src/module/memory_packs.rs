//! Memory packs from Entorhinal: consumer reads, activation, registry follow and legacy wakes.

use super::*;

impl<C: RunnerClient + Router + Send + Sync + 'static> Module<C> {
    /// Entorhinal's `catalog_consumer.check` or `catalog_consumer.prefetch`
    /// for memory packs: `params` as sent, the answer's result or a
    /// refusal. Pack bytes are read through Entorhinal on this module's own
    /// route.
    pub(crate) async fn catalog_consumer(
        &self,
        method: &str,
        params: Value,
    ) -> Result<Value, cortexkit_role_compaction::wire::Refusal> {
        let source = Arc::new(
            crate::memory_pack_service::entorhinal_packs::EntorhinalPacks::new(Arc::clone(
                &self.inner.client,
            )),
        );
        crate::memory_profile::consumer::answer_with_active(
            &self.inner.packs,
            source,
            method,
            params,
            crate::memory_pack_service::activation::active_packages(self.inner.client.as_ref()),
        )
        .await
    }

    /// A chat's memory context, ready to render a first view from; `Err` when
    /// its saved state could not be read.
    pub(crate) async fn memories_of(
        &self,
        chat: &SessionRef,
    ) -> Result<Option<crate::memory_profile::MemoryContext>, String> {
        project_packs::of_stored_chat(&self.inner, chat).await
    }

    /// Follow Entorhinal's change markers on `bus`
    /// ([`crate::entorhinal_changes`]): each change reads every live
    /// session's workspace again and wakes a legacy project round.
    /// Keep the returned handle until shutdown to keep following the registry.
    pub fn spawn_entorhinal_follow(&self, bus: Arc<crate::bus::Bus>) -> MarkerTask {
        let module = self.clone();
        let state = Arc::clone(&self.inner.entorhinal_watch);
        entorhinal_changes::spawn_marker(bus, state, entorhinal_changes::KEY, move || {
            module.registry_changed();
        })
    }

    /// Apply ready catalog installs on startup and on Entorhinal marker
    /// changes. Keep the handle until shutdown; chat setup never waits for it.
    /// `service` is asked for a restart when an install changes which nightly
    /// tasks have settings.
    pub fn spawn_memory_pack_activation(
        &self,
        bus: Arc<crate::bus::Bus>,
        service: Option<subc_client_rs::ModuleHandle>,
    ) -> crate::memory_pack_service::activation::ActivationTask {
        let module = self.clone();
        crate::memory_pack_service::activation::spawn(
            Arc::clone(&self.inner.client),
            Arc::clone(&self.inner.packs),
            Arc::clone(&self.inner.pack_activation_wake),
            bus,
            self.inner.db.clone(),
            service.map(|handle| Arc::new(handle) as _),
            move || project_packs::wake(&module),
        )
    }

    /// Whether the watch on Entorhinal's change markers is up.
    #[cfg(test)]
    pub(crate) fn entorhinal_watch_up(&self) -> bool {
        self.inner.entorhinal_watch.is_up()
    }

    #[cfg(test)]
    pub(crate) fn observe_workspace_reads(&self) {
        *self.inner.workspace_reads.lock().unwrap() = Some(Vec::new());
    }

    /// Once the marker is processed, all reads it dispatched have registered
    /// completion receivers, even the ones that have not yet started.
    #[cfg(test)]
    pub(crate) async fn registry_marker_processed(&self) {
        self.inner.entorhinal_watch.observed.notified().await;
        self.pack_follow_reads_finished().await;
    }

    #[cfg(test)]
    pub(super) async fn pack_follow_reads_finished(&self) {
        let reads = std::mem::take(self.inner.workspace_reads.lock().unwrap().as_mut().unwrap());
        for read in reads {
            read.await.expect("the project context read must finish");
        }
    }

    /// A registry change wakes folder reads for live sessions, the legacy
    /// project round, and the memory pack activation worker.
    pub(crate) fn registry_changed(&self) {
        self.inner.pack_activation_wake.notify_one();
        self.inner.legacy_wake.registry_changed();
        project_packs::wake(self);
    }

    /// Move keys left by the 0.49 plugin or by a confirmed fleet join, in the
    /// background ([`crate::legacy_projects`]).
    pub fn spawn_legacy_projects(&self, consumer: crate::transport::SharedConsumer) {
        let Some(db) = self.inner.db.clone() else {
            return;
        };
        let client = Arc::clone(&self.inner.client);
        let wake = Arc::clone(&self.inner.legacy_wake);
        tokio::spawn(async move {
            let join_reader = crate::replica::join_history::EntorhinalJoinHistory(consumer);
            tokio::join!(
                crate::legacy_projects::run_for_installs(
                    client.as_ref(),
                    Arc::clone(&db),
                    Arc::clone(&wake)
                ),
                crate::legacy_projects::joins::run(&join_reader, db, wake),
            );
        });
    }

    /// What wakes the legacy project rounds, for the tests.
    #[cfg(test)]
    pub(crate) fn legacy_wake(&self) -> &Arc<crate::legacy_projects::Wake> {
        &self.inner.legacy_wake
    }
}
