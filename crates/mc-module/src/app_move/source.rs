//! Admission reads only the old schema; the private copy gets the page check.

use std::path::Path;

use cortexkit_role_compaction::wire::Refusal;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::context_db::ContextDb;
use crate::import::old_store::{self, OldStoreRead, OldStoreState};

use super::wire::Source;

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct Observed {
    pub schema: i64,
    pub fingerprint: OldStoreState,
}

impl Observed {
    pub fn public(&self) -> Source {
        Source {
            schema: self.schema,
            bytes: self.fingerprint.bytes(),
        }
    }
}

pub(super) fn no_old_store() -> Refusal {
    Refusal::new(
        "no_old_store",
        "There is no Magic Context data to move.",
        None,
    )
}

pub(super) fn damaged() -> Refusal {
    Refusal::new(
        "old_store_damaged",
        "The old database is damaged, so it can't be moved.",
        None,
    )
}

pub(super) fn fingerprint(path: &Path) -> Result<OldStoreState, Refusal> {
    old_store::store_state(path)
        .map_err(|_| damaged())?
        .ok_or_else(no_old_store)
}

pub(super) fn probe(
    path: &Path,
    db: &ContextDb,
    available: impl FnOnce(&Path) -> std::io::Result<u64>,
) -> Result<Observed, Refusal> {
    let before = fingerprint(path)?;
    let schema = match old_store::probe_move(path, db).map_err(|_| super::busy())? {
        OldStoreRead::None => return Err(no_old_store()),
        OldStoreRead::Plugin { schema, .. } => schema,
        OldStoreRead::Unreadable {
            schema: Some(schema),
            ..
        } if schema < 95 => schema,
        OldStoreRead::Unreadable { .. } => return Err(damaged()),
    };
    if schema < 95 {
        return Err(Refusal::new(
            "old_store_too_old",
            "The old data comes from a version before 0.48. Update the old plugin once and start the app, then try again.",
            Some(json!({"schema": schema, "needs": 95})),
        ));
    }
    let after = fingerprint(path)?;
    if after != before {
        return Err(super::busy());
    }
    let needs = before.bytes().saturating_mul(2);
    let folder = db.path.parent().unwrap_or_else(|| Path::new("."));
    let free = available(folder).map_err(super::internal)?;
    if free < needs {
        return Err(disk_full(needs, free));
    }
    Ok(Observed {
        schema,
        fingerprint: before,
    })
}

pub(super) fn disk_full(needs: u64, free: u64) -> Refusal {
    // Show enough space to finish, without rounding the available space up.
    let tenths = |n: u64| format!("{}.{}", n / 10, n % 10);
    let (needs_gb, free_gb) = (
        tenths(needs.div_ceil(100_000_000)),
        tenths(free / 100_000_000),
    );
    Refusal::new(
        "disk_full",
        format!("The move needs {needs_gb} GB of free disk space. {free_gb} GB are free."),
        Some(json!({"needs_bytes": needs, "free_bytes": free})),
    )
}
