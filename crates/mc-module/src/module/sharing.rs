//! Sharing memories and bus publishing: docs and attribution notices, memory wakes, and the replica.

use super::*;

impl<C: RunnerClient + Router + Send + Sync + 'static> Module<C> {
    /// Publish the docs-upkeep proposals' bus notices through `notices` in
    /// the dreamer's rounds ([`crate::bus`]). Only the first call takes
    /// effect; a module without one publishes none.
    pub fn publish_docs_notices_with(&self, notices: crate::bus::DocsNotices) {
        let _ = self.inner.docs_notices.set(Arc::new(notices));
    }

    /// Publish the attribution facts' bus events through `events`: right
    /// after each commit that stores a fact, and every unsent one again in
    /// the dreamer's rounds ([`crate::attribution`]). Only the first call
    /// takes effect. Without `mc.db` there are no facts to publish.
    pub fn publish_attribution_with(&self, events: crate::bus::AttributionEvents) {
        let events = Arc::new(events);
        if self
            .inner
            .attribution_events
            .set(Arc::clone(&events))
            .is_err()
        {
            return;
        }
        let Some(db) = self.inner.db.clone() else {
            return;
        };
        let wake = Arc::new(tokio::sync::Notify::new());
        db.wake_on_attribution_facts(Arc::clone(&wake));
        tokio::spawn(crate::bus::run_attribution_events(events, db, wake));
    }

    /// Wake other modules on `bus` after each committed change to memories a
    /// session's head can show ([`crate::memory_changed`]). Without
    /// `mc.db` nothing changes.
    pub fn spawn_memory_wakes(&self, bus: Arc<crate::bus::Bus>) {
        let Some(db) = self.inner.db.clone() else {
            return;
        };
        let wakes = Arc::new(crate::memory_changed::MemoryWakes::default());
        let publisher = crate::memory_changed::publisher_for(&db, bus, &wakes);
        tokio::spawn(crate::memory_changed::run(publisher, db, wakes));
    }

    /// Share memories with the user's other computers through the hub, in
    /// a build with the `memory-replica` feature ([`crate::replica::live`]):
    /// the hub connection comes from ck-bus over `consumer`, and the box id
    /// from `bus`. `None` in a build without the feature, or without
    /// `mc.db`; stop the task with the module.
    pub fn spawn_replica(
        &self,
        consumer: crate::transport::SharedConsumer,
        bus: Arc<crate::bus::Bus>,
    ) -> Option<crate::replica::live::ReplicaTask> {
        let db = self.inner.db.clone()?;
        let task = crate::replica::live::start(db, consumer, bus, self.inner.sharing.clone())?;
        #[cfg(feature = "memory-replica")]
        let _ = self.inner.replica_health.set(Arc::clone(&task.health));
        Some(task)
    }
}
