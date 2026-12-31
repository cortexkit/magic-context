//! Replica state for the daemon's memory-only health hook.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

use crate::context_db::ContextDb;

use super::hub::StreamSpace;
use super::hub_gate::HubGate;

/// The replica loop samples the store at its existing wakeups. Only one
/// ck-mc process serves a store, and the older TypeScript plugins refuse to
/// open a store at this schema version, so no other process can change these
/// rows behind the replica loop's back.
pub(crate) struct Health {
    pub(crate) started: Instant,
    sample: Mutex<Option<Sample>>,
    failure: Mutex<Option<Failure>>,
    space: Mutex<Option<SpaceSample>>,
    space_full: AtomicBool,
    gate: Arc<HubGate>,
    pub(crate) shared: std::sync::OnceLock<Arc<crate::sharing_live::report::Health>>,
    draining: AtomicBool,
    rollout_stuck: AtomicBool,
    rollout_note: Mutex<Option<&'static str>>,
}

#[derive(Clone, Copy)]
pub(crate) struct SpaceSample {
    pub(crate) at: Instant,
    pub(crate) space: StreamSpace,
}

#[derive(Clone)]
pub(crate) struct Failure {
    pub(crate) since: Instant,
    pub(crate) kind: &'static str,
    pub(crate) error: String,
}

#[derive(Clone)]
pub(crate) struct Sample {
    pub(crate) at: Instant,
    pub(crate) store: Result<Store, String>,
}

#[derive(Clone, Copy)]
pub(crate) struct Store {
    pub(crate) unsent_count: u64,
    pub(crate) local_only_count: u64,
    pub(crate) reject_count: u64,
    pub(crate) auth_reject_count: u64,
    pub(crate) routine_skip_count: u64,
    /// The stream stops at the first message whose fleet key generation
    /// (epoch) is missing locally, so only one epoch can hold it at a time.
    pub(crate) hold: Option<(u64, i64)>,
}

#[cfg(test)]
impl Default for Health {
    fn default() -> Self {
        Self::new(Arc::new(HubGate::new(Arc::new(
            super::hub_gate::UnavailableStatus,
        ))))
    }
}

impl Health {
    pub(crate) fn new(gate: Arc<HubGate>) -> Self {
        Self {
            started: Instant::now(),
            sample: Mutex::new(None),
            failure: Mutex::new(None),
            space: Mutex::new(None),
            space_full: AtomicBool::new(false),
            gate,
            shared: std::sync::OnceLock::new(),
            draining: AtomicBool::new(false),
            rollout_stuck: AtomicBool::new(false),
            rollout_note: Mutex::new(None),
        }
    }

    pub(super) fn set_draining(&self, draining: bool) {
        self.draining.store(draining, Ordering::Relaxed);
    }

    pub(super) fn draining(&self) -> bool {
        self.draining.load(Ordering::Relaxed)
    }

    pub(super) fn set_rollout_stuck(&self, stuck: bool) {
        self.rollout_stuck.store(stuck, Ordering::Relaxed);
    }

    pub(super) fn set_rollout_note(&self, note: Option<&'static str>) {
        *self
            .rollout_note
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = note;
    }

    pub(crate) fn rollout_metrics(&self, metrics: &mut serde_json::Value) {
        if self.rollout_stuck.load(Ordering::Relaxed) {
            metrics["shared_change_over"] = "stuck".into();
            metrics["shared_change_over_reason"] = super::change_over::STUCK.into();
        }
        if let Some(note) = *self
            .rollout_note
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        {
            metrics["shared_change_over_hub"] = note.into();
        }
    }

    pub(super) fn record_space(&self, space: StreamSpace) {
        *self.space.lock().unwrap_or_else(PoisonError::into_inner) = Some(SpaceSample {
            at: Instant::now(),
            space,
        });
    }

    pub(crate) fn space(&self) -> Option<SpaceSample> {
        *self.space.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn set_space_full(&self, full: bool) {
        self.space_full.store(full, Ordering::Relaxed);
    }

    pub(crate) fn space_full(&self) -> bool {
        self.space_full.load(Ordering::Relaxed)
    }

    pub(super) fn set_failure(&self, failure: Option<Failure>) {
        *self.failure.lock().unwrap_or_else(PoisonError::into_inner) = failure;
    }

    pub(crate) fn failure(&self) -> Option<Failure> {
        self.failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn hub_hold_age(&self) -> Option<Duration> {
        self.gate.held_since().map(|since| since.elapsed())
    }

    pub(crate) fn join_hold_count(&self) -> usize {
        usize::from(self.gate.join_held())
    }

    /// Sharing is held because Entorhinal's join history cannot be read.
    pub(crate) fn join_history_unreadable(&self) -> bool {
        self.gate.join_history_unreadable()
    }

    /// The loop is the only writer. Never hold the snapshot lock across SQL,
    /// and cap the read rate even during catch-up or repeated local writes.
    pub(super) fn refresh(&self, db: &ContextDb) {
        if self
            .sample
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(|sample| sample.at.elapsed() < super::live::IDLE)
        {
            return;
        }

        let store = db
            .with_connection(read_store)
            .map_err(|error| error.to_string());

        *self.sample.lock().unwrap_or_else(PoisonError::into_inner) = Some(Sample {
            at: Instant::now(),
            store,
        });
    }

    pub(crate) fn read(&self) -> Result<Option<Sample>, &'static str> {
        self.sample
            .try_lock()
            .map(|sample| sample.clone())
            .map_err(|_| "replica health snapshot unavailable")
    }
}

fn read_store(conn: &mut rusqlite::Connection) -> rusqlite::Result<Store> {
    let (unsent_count, local_only_count) = super::sharing::backlog(conn)?;
    let (auth_reject_count, _) = super::epochs::authentication_rejects(conn)?;
    // Older versions recorded these two kinds of harmless skips as refusals.
    // Do not count them as refusals while they age out of the table.
    conn.query_row(
        "SELECT (SELECT COUNT(*) FROM replica_rejects
                  WHERE reason NOT GLOB 'a copy of *, applied here before: a send tried again after the hub''s duplicate window'
                    AND reason NOT GLOB 'a dreamer change written under generation *, older than generation * the stream holds a change of this row under'),
                COALESCE((SELECT CAST(value AS INTEGER) FROM schema_migrations_meta WHERE key = ?1), 0),
                 held_epoch, held_since FROM replica_state WHERE id = 1",
        [super::ROUTINE_SKIPS_KEY],
        |row| Ok(Store {
            unsent_count,
            local_only_count,
            reject_count: crate::store::read_unsigned(row, 0)?,
            auth_reject_count,
            routine_skip_count: crate::store::read_unsigned(row, 1)?,
            hold: match crate::store::read_optional_unsigned(row, 2)? {
                Some(epoch) => Some((epoch, row.get(3)?)),
                None => None,
            },
        }),
    )
}
