//! Admit memory sharing only after the stream's fleet is installed and its
//! join, if any, has been applied to the store.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tokio::time::Instant;

use async_trait::async_trait;

use super::join_history::{self, JoinHistoryReader};
use super::join_outbox::OldProjects;
use super::join_status::{JoinStatus, JoinStatusReader};
use crate::context_db::ContextDb;

/// The two facts from Entorhinal that matter to memory sharing.
pub struct HubStatus {
    pub state: String,
    pub installed_hub_id: Option<String>,
}

#[async_trait]
pub trait MoveStatus: Send + Sync {
    /// `None` when no status can be read.
    async fn read(&self) -> Option<HubStatus>;
}

#[cfg(all(test, feature = "memory-replica"))]
pub(super) struct UnavailableStatus;

#[cfg(all(test, feature = "memory-replica"))]
#[async_trait]
impl MoveStatus for UnavailableStatus {
    async fn read(&self) -> Option<HubStatus> {
        None
    }
}

pub struct HubGate {
    reader: Arc<dyn MoveStatus>,
    join: Option<JoinGate>,
    registry_changed: AtomicBool,
    /// Keep a single hold across connection replacements while the task runs.
    held_since: Mutex<Option<Instant>>,
}

struct JoinGate {
    reader: Arc<dyn JoinStatusReader>,
    history: Arc<dyn JoinHistoryReader>,
    db: Arc<ContextDb>,
    held: AtomicBool,
    projects: Mutex<Arc<OldProjects>>,
    /// The last history read gave no answer.
    history_unreadable: AtomicBool,
    /// What the store records of that, once this process has written it.
    history_recorded: Mutex<Option<bool>>,
}

impl JoinGate {
    /// Keep the doctor's record of an unreadable history in step with the
    /// latest read, writing only when the observation changes.
    async fn observe_history(&self, unreadable: bool) {
        self.history_unreadable.store(unreadable, Ordering::Release);
        if *self
            .history_recorded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            == Some(unreadable)
        {
            return;
        }
        let db = Arc::clone(&self.db);
        let written = tokio::task::spawn_blocking(move || {
            db.with_connection(|conn| {
                super::sharing::record_join_history_unreadable(
                    conn,
                    unreadable,
                    crate::memory_writes::now_ms(),
                )
            })
        })
        .await;
        if matches!(written, Ok(Ok(()))) {
            *self
                .history_recorded
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(unreadable);
        }
    }

    async fn admitted(&self) -> bool {
        // Check a fresh pair at each boundary. An old reply from either read
        // could miss a join that finished just before sharing starts.
        let (status, checked) = tokio::join!(
            self.reader.read(),
            join_history::checked(self.history.as_ref(), &self.db)
        );
        self.observe_history(checked.is_none()).await;
        let Some(checked) = checked else {
            return false;
        };
        let matching_status = match (status, checked.history.last()) {
            (Some(JoinStatus::Inactive), None) => true,
            (Some(JoinStatus::Done { hub_id, done_at_ms }), Some(last)) => {
                last.hub_id == hub_id && last.done_at_ms == done_at_ms
            }
            _ => false,
        };
        let applied = checked
            .history
            .iter()
            .all(|join| checked.recorded.iter().any(|entry| entry.same_stamp(join)));
        *self.projects.lock().unwrap_or_else(PoisonError::into_inner) = Arc::new(
            OldProjects::from_joins(checked.history.into_iter().chain(checked.recorded)),
        );
        matching_status && applied && checked.conflict.is_none()
    }
}

impl HubGate {
    pub fn new(reader: Arc<dyn MoveStatus>) -> Self {
        Self {
            reader,
            join: None,
            registry_changed: AtomicBool::new(false),
            held_since: Mutex::new(None),
        }
    }

    pub(crate) fn with_join(
        reader: Arc<dyn MoveStatus>,
        join: Arc<dyn JoinStatusReader>,
        history: Arc<dyn JoinHistoryReader>,
        db: Arc<ContextDb>,
    ) -> Self {
        Self {
            join: Some(JoinGate {
                reader: join,
                history,
                db,
                held: AtomicBool::new(false),
                projects: Mutex::new(Arc::new(OldProjects::default())),
                history_unreadable: AtomicBool::new(false),
                history_recorded: Mutex::new(None),
            }),
            ..Self::new(reader)
        }
    }

    #[cfg(feature = "memory-replica")]
    pub(crate) fn join_held(&self) -> bool {
        self.join
            .as_ref()
            .is_some_and(|join| join.held.load(Ordering::Acquire))
    }

    /// Sharing is held because the join history read gave no answer.
    #[cfg(feature = "memory-replica")]
    pub(crate) fn join_history_unreadable(&self) -> bool {
        self.join.as_ref().is_some_and(|join| {
            join.held.load(Ordering::Acquire) && join.history_unreadable.load(Ordering::Acquire)
        })
    }

    #[cfg(feature = "memory-replica")]
    pub(crate) fn held_since(&self) -> Option<Instant> {
        *self
            .held_since
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn registry_changed(&self) {
        self.registry_changed.store(true, Ordering::Release);
    }

    pub(crate) fn old_projects(&self) -> Arc<OldProjects> {
        static EMPTY: std::sync::LazyLock<Arc<OldProjects>> =
            std::sync::LazyLock::new(Default::default);
        self.join.as_ref().map_or_else(
            || Arc::clone(&EMPTY),
            |join| Arc::clone(&join.projects.lock().unwrap_or_else(PoisonError::into_inner)),
        )
    }

    /// Read the installation state for the hub this round already uses.
    /// A later change is detected at a work boundary, not by cancelling an
    /// operation that is already in flight.
    pub(super) async fn may_use_stream(&self, stream_hub_id: Option<&str>) -> bool {
        let status = self.reader.read().await;
        let state = status
            .as_ref()
            .map_or("unavailable", |status| status.state.as_str());
        let installed_hub_id = status
            .as_ref()
            .and_then(|status| status.installed_hub_id.as_deref());
        let admitted = state == "installed"
            && stream_hub_id
                .zip(installed_hub_id)
                .is_some_and(|(stream, installed)| !installed.is_empty() && stream == installed);
        let stream_hub_id = stream_hub_id.unwrap_or("unknown");
        let installed_hub_id = installed_hub_id
            .filter(|id| !id.is_empty())
            .unwrap_or("unknown");
        {
            let mut held = self
                .held_since
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if admitted {
                if held.take().is_some() {
                    tracing::info!(%state, %stream_hub_id, %installed_hub_id, "ck-mc: replica: memory sharing resumed for the installed hub");
                }
            } else if held.is_none() {
                *held = Some(Instant::now());
                tracing::info!(%state, %stream_hub_id, %installed_hub_id, "ck-mc: replica: memory sharing is waiting for the installed hub");
            }
        }
        if let Some(join) = &self.join {
            let join_held = admitted && !join.admitted().await;
            if join.held.swap(join_held, Ordering::AcqRel) != join_held {
                tracing::info!(%stream_hub_id, join_held, "ck-mc: replica: fleet join admission changed");
            }
            return admitted && !join_held;
        }
        admitted
    }
}

/// A round rechecks only its original stream identity; it cannot switch hubs.
pub(crate) struct Admission<'a> {
    stream: Option<(&'a HubGate, Option<&'a str>)>,
}

#[derive(Debug)]
pub(crate) enum RoundError {
    Held,
    Failed(String),
}

impl From<String> for RoundError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

impl RoundError {
    #[cfg(test)]
    pub(super) fn ungated(self) -> String {
        match self {
            Self::Failed(error) => error,
            Self::Held => unreachable!("an ungated fixture cannot be held by the hub state"),
        }
    }
}

impl<'a> Admission<'a> {
    pub(crate) fn new(gate: &'a HubGate, id: Option<&'a str>) -> Self {
        Self {
            stream: Some((gate, id)),
        }
    }

    #[cfg(test)]
    pub(super) fn ungated() -> Self {
        Self { stream: None }
    }

    pub(super) fn old_projects(&self) -> Arc<OldProjects> {
        self.stream.map_or_else(
            || Arc::new(OldProjects::default()),
            |(gate, _)| gate.old_projects(),
        )
    }

    pub(crate) async fn boundary(&self) -> Result<(), RoundError> {
        if let Some((gate, id)) = self.stream {
            loop {
                // Clear before reading so a revision that arrives while the
                // call is in flight cannot be erased by its reply.
                gate.registry_changed.swap(false, Ordering::AcqRel);
                if !gate.may_use_stream(id).await {
                    return Err(RoundError::Held);
                }
                if !gate.registry_changed.load(Ordering::Acquire) {
                    break;
                }
            }
        }
        Ok(())
    }

    /// Between work boundaries, read the status only if the marker changed.
    pub(super) async fn checkpoint(&self) -> Result<(), RoundError> {
        self.checkpoint_changed().await.map(|_| ())
    }

    pub(super) async fn checkpoint_changed(&self) -> Result<bool, RoundError> {
        if self
            .stream
            .is_some_and(|(gate, _)| gate.registry_changed.load(Ordering::Acquire))
        {
            self.boundary().await?;
            return Ok(true);
        }
        Ok(false)
    }
}
