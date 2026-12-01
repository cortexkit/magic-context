//! Read the last finished fleet join from Entorhinal.

use std::{future::Future, time::Duration};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::json;
use subc_client_rs::CallOptions;
use subc_protocol::{BindIdentity, RouteTarget};

use crate::transport::SharedConsumer;

const OP: &str = "hub.join_status";
const TIMEOUT: Duration = Duration::from_secs(5);

#[async_trait]
pub(crate) trait JoinStatusReader: Send + Sync {
    /// `None` means the state is unknown, not that there was no join.
    async fn read(&self) -> Option<JoinStatus>;
}

pub(crate) struct EntorhinalJoinStatus(pub SharedConsumer);

#[async_trait]
impl JoinStatusReader for EntorhinalJoinStatus {
    async fn read(&self) -> Option<JoinStatus> {
        read_status(self.0.get(), |consumer| async move {
            consumer
                .call(
                    RouteTarget::ManagementSurface {
                        module_id: "entorhinal".into(),
                    },
                    BindIdentity::new(crate::MODULE_ID, "hub-join-status"),
                    request(),
                    CallOptions {
                        timeout: TIMEOUT,
                        ..CallOptions::default()
                    },
                )
                .await
        })
        .await
    }
}

fn request() -> Vec<u8> {
    serde_json::to_vec(&json!({"method": OP, "params": {}})).expect("the request is JSON")
}

async fn read_status<C, GetError, CallError, Call>(
    consumer: impl Future<Output = Result<C, GetError>>,
    call: impl FnOnce(C) -> Call,
) -> Option<JoinStatus>
where
    Call: Future<Output = Result<Vec<u8>, CallError>>,
{
    let reply = tokio::time::timeout(TIMEOUT, async {
        let consumer = consumer.await.ok()?;
        call(consumer).await.ok()
    })
    .await
    .ok()??;
    decode(&reply)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    Project,
    Agent,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct IdChange {
    pub kind: Kind,
    pub old_id: String,
    pub new_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct FinishedJoin {
    pub hub_id: String,
    pub done_at_ms: i64,
    pub id_changes: Vec<IdChange>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum JoinStatus {
    Inactive,
    Done(FinishedJoin),
}

#[derive(Deserialize)]
struct Reply {
    result: Status,
}

// Nonfinal states do not carry a complete list, so no change is read from them.
#[derive(Deserialize)]
struct Status {
    state: State,
    hub_id: Option<String>,
    done_at_ms: Option<i64>,
    id_changes: Option<Vec<IdChange>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    None,
    JoinPending,
    Applying,
    Done,
}

fn decode(bytes: &[u8]) -> Option<JoinStatus> {
    let status = serde_json::from_slice::<Reply>(bytes).ok()?.result;
    match status.state {
        State::None | State::JoinPending | State::Applying => Some(JoinStatus::Inactive),
        State::Done => {
            let hub_id = status.hub_id.filter(|id| !id.is_empty())?;
            let id_changes = status.id_changes?;
            if id_changes.iter().any(|pair| {
                pair.old_id.is_empty() || pair.new_id.is_empty() || pair.old_id == pair.new_id
            }) {
                return None;
            }
            Some(JoinStatus::Done(FinishedJoin {
                hub_id,
                done_at_ms: status.done_at_ms?,
                id_changes,
            }))
        }
    }
}

#[cfg(test)]
mod tests;
