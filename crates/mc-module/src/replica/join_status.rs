//! Read whether a fleet join is in progress and the last finished stamp.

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
        management_read(&self.0, OP, "hub-join-status", decode).await
    }
}

pub(super) async fn management_read<T>(
    transport: &SharedConsumer,
    method: &str,
    bind: &str,
    decode: fn(&[u8]) -> Option<T>,
) -> Option<T> {
    read_reply(
        transport.get(),
        |consumer| async move {
            consumer
                .call(
                    RouteTarget::ManagementSurface {
                        module_id: "entorhinal".into(),
                    },
                    BindIdentity::new(crate::MODULE_ID, bind),
                    request(method),
                    CallOptions {
                        timeout: TIMEOUT,
                        ..CallOptions::default()
                    },
                )
                .await
        },
        decode,
    )
    .await
}

fn request(method: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({"method": method, "params": {}})).expect("the request is JSON")
}

async fn read_reply<C, GetError, CallError, Call, T>(
    consumer: impl Future<Output = Result<C, GetError>>,
    call: impl FnOnce(C) -> Call,
    decode: impl FnOnce(&[u8]) -> Option<T>,
) -> Option<T>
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum JoinStatus {
    Inactive,
    InProgress,
    Done { hub_id: String, done_at_ms: i64 },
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
        State::None => Some(JoinStatus::Inactive),
        State::JoinPending | State::Applying => Some(JoinStatus::InProgress),
        State::Done => {
            let hub_id = status.hub_id.filter(|id| !id.is_empty())?;
            let id_changes = status.id_changes?;
            if id_changes.iter().any(|pair| {
                pair.old_id.is_empty() || pair.new_id.is_empty() || pair.old_id == pair.new_id
            }) {
                return None;
            }
            Some(JoinStatus::Done {
                hub_id,
                done_at_ms: status.done_at_ms?,
            })
        }
    }
}

#[cfg(test)]
mod tests;
