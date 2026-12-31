use super::{Module, Router, RunnerClient};
use crate::bus::{routing_changes, Bus};
use std::sync::Arc;

impl<C: RunnerClient + Router + Send + Sync + 'static> Module<C> {
    /// Start after the nightly scheduler has recovered interrupted runs.
    pub fn spawn_routing_changes(&self, bus: Arc<Bus>) -> tokio::task::JoinHandle<()> {
        let module = self.clone();
        tokio::spawn(async move {
            routing_changes::follow(&bus, |at| module.routing_changed(at)).await;
        })
    }

    pub(crate) fn routing_changed(&self, observed_at_ms: i64) {
        self.retry_summary_routes(observed_at_ms);
        super::app_waits::settings_changed(self);
        let inner = &self.inner;
        if let (Some(engine), Some(db)) = (&inner.dreamer, &inner.db) {
            // Keep the nightly store checks off the bus reader's runtime.
            let (scheduler, db) = (engine.clone(), db.clone());
            engine.spawn(async move {
                scheduler.retry_routes(&db, observed_at_ms);
            });
        }
    }
}
