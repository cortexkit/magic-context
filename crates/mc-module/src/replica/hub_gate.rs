//! Admission to the memory stream uses the local fleet installation status.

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
    /// Keep a single hold across connection replacements while the task runs.
    held_since: Mutex<Option<Instant>>,
}

impl HubGate {
    pub fn new(reader: Arc<dyn MoveStatus>) -> Self {
        Self {
            reader,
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

    /// Decide before reading from or sending to the stream, and before
    /// checking whether a new stream requires a cursor reset and requeue.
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
