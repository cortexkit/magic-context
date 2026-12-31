use std::{
    sync::{Mutex, PoisonError},
    time::Duration,
};

use mc_db::shared_store::{SharingCounts, SqliteStore};
use mc_share::hub::FileSpace;
use serde_json::{json, Value};
use tokio::time::Instant;

use crate::replica::sharing::State;

pub(super) const SAMPLE_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(crate) struct Health(Mutex<Snapshot>);

#[derive(Clone, Default)]
pub(crate) struct Snapshot {
    state: State,
    counts: Option<SharingCounts>,
    engine: Option<mc_share::Health>,
    space: Option<FileSpace>,
    sampled: Option<Instant>,
}

impl Health {
    pub(crate) fn snapshot(&self) -> Snapshot {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn set_state(&self, state: State) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).state = state;
    }

    /// There is no timer for health. After a registry-triggered eligibility
    /// check, replace stale waiting counts immediately. Otherwise sample at
    /// most once in 30 seconds. Readers never wait on the store for a snapshot.
    pub(super) fn sample(
        &self,
        store: &mut SqliteStore,
        now_ms: i64,
        policy_changed: bool,
    ) -> bool {
        if !policy_changed
            && self
                .snapshot()
                .sampled
                .is_some_and(|at| at.elapsed() < SAMPLE_INTERVAL)
        {
            return false;
        }
        let counts = store.sharing_counts().ok();
        let engine = mc_share::health(store, now_ms).ok();
        let mut shared = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        shared.sampled = Some(Instant::now());
        let newly_broken = engine.as_ref().is_some_and(|health| health.broken_message)
            && !shared
                .engine
                .as_ref()
                .is_some_and(|health| health.broken_message);
        shared.counts = counts.or(shared.counts);
        shared.engine = engine.or_else(|| shared.engine.take());
        drop(shared);
        if newly_broken {
            tracing::warn!("ck-mc: shared memories: this computer found a broken shared message");
        }
        true
    }

    pub(super) fn record_space(&self, space: FileSpace) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).space = Some(space);
    }
}

impl Snapshot {
    fn waiting(&self) -> u64 {
        self.counts.map_or(0, |counts| counts.waiting as u64)
    }

    pub(crate) fn app(&self) -> Value {
        self.state.app(self.waiting())
    }

    pub(crate) fn key_hold(&self) -> bool {
        self.engine.as_ref().is_some_and(|health| {
            health.old_carried || health.old_inaccessible_head || health.carry_limit
        })
    }

    pub(crate) fn space_full(&self) -> bool {
        self.engine
            .as_ref()
            .is_some_and(|health| health.full_file_stream)
    }

    pub(crate) fn undisplayed_headline(&self) -> Option<String> {
        match self.counts.map(|counts| counts.undisplayed) {
            Some(1) => Some("1 shared memory was written by a newer version of Magic Context. It shows up here after `ck upgrade`.".to_owned()),
            Some(count) if count > 1 => Some(format!("{count} shared memories were written by a newer version of Magic Context. They show up here after `ck upgrade`.")),
            _ => None,
        }
    }

    pub(crate) fn write_metrics(&self, metrics: &mut Value) {
        metrics["memory_sharing"] = json!(self.state.headline(self.waiting()));
        metrics["replica_unsent_count"] = json!(self.counts.map(|counts| counts.waiting));
        metrics["replica_epoch_holds"] = json!(usize::from(self.key_hold()));
        metrics["replica"]["local_only_count"] = self
            .engine
            .as_ref()
            .map_or(Value::Null, |h| json!(h.private_rows));
        metrics["replica_hub_used_bytes"] = json!(self.space.map(|space| space.used));
        metrics["replica_hub_limit_bytes"] = json!(self.space.map(|space| space.capacity));
        if self
            .engine
            .as_ref()
            .is_some_and(|health| health.broken_message)
        {
            metrics["shared_broken_message"] = json!(true);
        }
        let undisplayed = self.counts.map(|counts| counts.undisplayed);
        metrics["shared_undisplayed_count"] = json!(undisplayed);
        if let Some(message) = self.undisplayed_headline() {
            metrics["shared_undisplayed"] = json!(message);
            if let Some(headline) = metrics["headline"].as_array_mut() {
                headline.push(json!("shared_undisplayed"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unavailable_count_does_not_replace_the_last_good_sample() {
        use mc_share::store::Store;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(
            crate::context_db::ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap(),
        );
        let mut store = SqliteStore::new(db.clone());
        store
            .commit_local(None, crate::sharing_live::tests::project_version(), true)
            .unwrap();
        let health = Health::default();
        health.set_state(State::On);
        assert!(health.sample(&mut store, 0, true));
        assert_eq!(health.snapshot().app()["waiting_changes"], 1);
        // The count uses this index explicitly; the engine's state is still readable.
        db.with_connection(|conn| conn.execute_batch("DROP INDEX shared_changes_row").unwrap());
        assert!(store.sharing_counts().is_err());
        assert!(health.sample(&mut store, 1, true));
        assert_eq!(health.snapshot().app()["waiting_changes"], 1);
    }

    #[test]
    fn reported_counts_keep_the_app_shape_and_use_the_newer_build_headline_once() {
        let mut sample = Snapshot {
            state: State::On,
            counts: Some(SharingCounts {
                waiting: 12,
                undisplayed: 3,
            }),
            engine: Some(mc_share::Health {
                broken_message: true,
                private_rows: 5,
                ..Default::default()
            }),
            space: Some(FileSpace {
                used: 123,
                capacity: 1000,
            }),
            sampled: None,
        };
        assert_eq!(sample.app(), json!({"state":"on", "waiting_changes":12}));
        let mut metrics = json!({"headline": []});
        sample.write_metrics(&mut metrics);
        assert_eq!(metrics["replica_unsent_count"], 12);
        assert_eq!(metrics["replica"]["local_only_count"], 5);
        assert_eq!(metrics["replica_hub_used_bytes"], 123);
        assert_eq!(metrics["shared_broken_message"], true);
        assert!(metrics.get("replica_auth_rejects").is_none());
        assert_eq!(metrics["headline"], json!(["shared_undisplayed"]));
        assert_eq!(metrics["shared_undisplayed"], "3 shared memories were written by a newer version of Magic Context. They show up here after `ck upgrade`.");
        sample.counts.as_mut().unwrap().undisplayed = 1;
        assert_eq!(sample.undisplayed_headline().unwrap(), "1 shared memory was written by a newer version of Magic Context. It shows up here after `ck upgrade`.");
        sample.counts.as_mut().unwrap().undisplayed = 0;
        assert_eq!(sample.undisplayed_headline(), None);
    }
}
