//! Admission to the memory stream uses the local fleet installation status.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tokio::time::Instant;

use async_trait::async_trait;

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
    registry_changed: AtomicBool,
    /// Keep a single hold across connection replacements while the task runs.
    held_since: Mutex<Option<Instant>>,
}

impl HubGate {
    pub fn new(reader: Arc<dyn MoveStatus>) -> Self {
        Self {
            reader,
            registry_changed: AtomicBool::new(false),
            held_since: Mutex::new(None),
        }
    }

    #[cfg(feature = "memory-replica")]
    pub(super) fn held_since(&self) -> Option<Instant> {
        *self
            .held_since
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn registry_changed(&self) {
        self.registry_changed.store(true, Ordering::Release);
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
        let mut held = self
            .held_since
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let stream_hub_id = stream_hub_id.unwrap_or("unknown");
        let installed_hub_id = installed_hub_id
            .filter(|id| !id.is_empty())
            .unwrap_or("unknown");
        if admitted {
            if held.take().is_some() {
                tracing::info!(%state, %stream_hub_id, %installed_hub_id, "ck-mc: replica: memory sharing resumed for the installed hub");
            }
        } else if held.is_none() {
            *held = Some(Instant::now());
            tracing::info!(%state, %stream_hub_id, %installed_hub_id, "ck-mc: replica: memory sharing is waiting for the installed hub");
        }
        admitted
    }
}

/// A round rechecks only its original stream identity; it cannot switch hubs.
pub(super) struct Admission<'a> {
    stream: Option<(&'a HubGate, Option<&'a str>)>,
}

#[derive(Debug)]
pub(super) enum RoundError {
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
    pub(super) fn new(gate: &'a HubGate, id: Option<&'a str>) -> Self {
        Self {
            stream: Some((gate, id)),
        }
    }

    #[cfg(test)]
    pub(super) fn ungated() -> Self {
        Self { stream: None }
    }

    pub(super) async fn boundary(&self) -> Result<(), RoundError> {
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
        if self
            .stream
            .is_some_and(|(gate, _)| gate.registry_changed.load(Ordering::Acquire))
        {
            self.boundary().await?;
        }
        Ok(())
    }
}
