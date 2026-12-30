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
    SqliteStore::new(db)
        .with_winner_hook(TableProjection::new("here".into()))
        .with_project_eligibility(|_, _| Ok(true))
        .apply(Update::Merge {
            source: None,
            versions: vec![version],
            carried: vec![],
        })
        .unwrap();
}
