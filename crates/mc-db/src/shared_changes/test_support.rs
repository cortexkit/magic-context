use std::sync::Arc;

use mc_share::{
    store::{Store, Update},
    Content, Rank, Version,
};
use serde_json::Value;

use crate::{
    context_db::ContextDb,
    shared_store::{SqliteStore, TableProjection},
};

mod transition;
pub use transition::{shared_versions, TransitionHub};

/// Apply a remote memory edit so a task test can check the revision fence
/// between its model read and its write, independently of transport.
pub fn apply_nightly_winner(db: Arc<ContextDb>, id: i64, lease: u64, change: (&str, Value)) {
    let version = db.with_connection(|conn| {
        let global = conn
            .query_row("SELECT global_id FROM memories WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .unwrap();
        let mut fields = super::build_body(conn, "memory", id, None)
            .unwrap()
            .unwrap();
        fields.insert(change.0.into(), change.1);
        Version::new(
            global,
            Rank {
                lease_number: lease,
                ..Rank::default()
            },
            Content::Body { fields },
        )
        .unwrap()
    });
    apply_versions(db, vec![version]);
}

/// Settle pending changes in the test database and return their versions.
pub fn pending_versions(db: Arc<ContextDb>) -> Vec<Version> {
    let mut store = SqliteStore::new(db).with_project_eligibility(|_, _| Ok(true));
    store.settle_local(200).unwrap();
    store.pending(200).unwrap()
}

/// Apply test versions through the same transaction hook as replication.
pub fn apply_versions(db: Arc<ContextDb>, versions: Vec<Version>) {
    SqliteStore::new(db)
        .with_winner_hook(TableProjection::new("here".into()))
        .with_project_eligibility(|_, _| Ok(true))
        .apply(Update::Merge {
            source: None,
            versions,
            carried: vec![],
        })
        .unwrap();
}
