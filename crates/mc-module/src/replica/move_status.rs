//! Read the local installation status from Entorhinal.

use std::{future::Future, time::Duration};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;
use subc_client_rs::CallOptions;
use subc_protocol::{BindIdentity, RouteTarget};

use super::hub_gate::{HubStatus, MoveStatus};
use crate::transport::SharedConsumer;

const OP: &str = "hub.move_status";
const TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct EntorhinalStatus(SharedConsumer);

impl EntorhinalStatus {
    pub(super) fn new(consumer: SharedConsumer) -> Self {
        Self(consumer)
    }
}

#[async_trait]
impl MoveStatus for EntorhinalStatus {
    async fn read(&self) -> Option<HubStatus> {
        read_status(self.0.get(), |consumer| async move {
            consumer
                .call(
                    RouteTarget::ManagementSurface {
                        module_id: "entorhinal".into(),
                    },
                    BindIdentity::new(crate::MODULE_ID, "hub-move-status"),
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

async fn read_status<C, GetError, CallError, Call>(
    consumer: impl Future<Output = Result<C, GetError>>,
    call: impl FnOnce(C) -> Call,
) -> Option<HubStatus>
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

// The request and reply shapes below are written by hand and pinned, by a
// test, to Entorhinal's tagged `hub-move-v1.1` sample file. No shared crate
// has a type for this read yet. `cortexkit-agent-identity` is the crate that
// holds the typed requests and replies of Entorhinal's other reads; when it
// publishes this one, use its type and delete these.
fn request() -> Vec<u8> {
    serde_json::to_vec(&json!({"method": OP, "params": {}})).expect("the request is JSON")
}

#[derive(Deserialize)]
struct Reply {
    result: Status,
}

#[derive(Deserialize)]
struct Status {
    state: String,
    installed_hub_id: Option<String>,
}

fn decode(bytes: &[u8]) -> Option<HubStatus> {
    let status = serde_json::from_slice::<Reply>(bytes).ok()?.result;
    Some(HubStatus {
        state: status.state,
        installed_hub_id: status.installed_hub_id,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::Value;
    use sha2::{Digest, Sha256};

    use super::*;
    use crate::replica::hub_gate::HubGate;

    macro_rules! sample {
        ($file:literal) => {
            include_bytes!(concat!("../../testdata/entorhinal-hub-move-v1.1/", $file))
        };
    }

    const SUMS: &[u8] = sample!("SHA256SUMS");
    const SUMS_SHA256: &str = "aeab6b7c465d65224cb2842ad641feaacf378db11a0674d2052dfa02fdbc095a";
    const MOVE_STATUS: &[u8] = sample!("move-status.json");
    const HUB_ID: &str = "1111111111111111111111111111111111111111111111111111111111111111";

    #[test]
    fn move_status_samples_are_pinned_to_the_tag() {
        assert_eq!(format!("{:x}", Sha256::digest(SUMS)), SUMS_SHA256);
        let files: [(&str, &[u8]); 3] = [
            ("admit-move.json", sample!("admit-move.json")),
            ("cancel-move.json", sample!("cancel-move.json")),
            ("move-status.json", MOVE_STATUS),
        ];
        let sums = std::str::from_utf8(SUMS).unwrap();
        assert_eq!(sums.lines().count(), files.len());
        for (name, bytes) in files {
            let digest = format!("{:x}  {name}", Sha256::digest(bytes));
            assert!(
                sums.lines().any(|line| line == digest),
                "{name} differs from the tag"
            );
        }
    }

    struct SampleReply(Vec<u8>);

    #[async_trait]
    impl MoveStatus for SampleReply {
        async fn read(&self) -> Option<HubStatus> {
            decode(&self.0)
        }
    }

    fn entries() -> Vec<Value> {
        serde_json::from_slice(MOVE_STATUS).unwrap()
    }

    #[tokio::test]
    async fn reader_does_not_call_when_consumer_acquisition_fails() {
        let reply = read_status(
            std::future::ready(Err::<(), _>("not connected")),
            |()| -> std::future::Ready<Result<Vec<u8>, ()>> {
                panic!("a management call requires a consumer")
            },
        )
        .await;
        assert!(reply.is_none());
    }

    #[tokio::test]
    async fn reader_returns_no_status_for_a_refusal_reply() {
        let refusal = entries().remove(5)["reply"].clone();
        assert_eq!(refusal["code"], "invalid_params");
        let reply = read_status(async { Ok::<_, ()>(()) }, |()| async move {
            serde_json::to_vec(&refusal)
        })
        .await;
        assert!(reply.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn reader_deadline_includes_consumer_acquisition_and_the_call() {
        let started = tokio::time::Instant::now();
        let reply = read_status(
            async {
                tokio::time::sleep(Duration::from_secs(2)).await;
                Ok::<_, ()>(())
            },
            |()| async {
                tokio::time::sleep(Duration::from_secs(4)).await;
                Ok::<_, ()>(
                    br#"{"result":{"state":"installed","installed_hub_id":"hub"}}"#.to_vec(),
                )
            },
        )
        .await;
        assert_eq!(started.elapsed(), Duration::from_secs(5));
        assert!(reply.is_none());
    }

    #[tokio::test]
    async fn reader_returns_no_status_for_a_failed_management_call() {
        let reply = read_status(async { Ok::<_, ()>(()) }, |()| async {
            Err::<Vec<u8>, _>("transport closed")
        })
        .await;
        assert!(reply.is_none());
    }

    #[tokio::test]
    async fn every_tagged_move_status_reply_decodes_and_gates_as_expected() {
        let entries = entries();
        let expected = [
            Some(("installed", Some(HUB_ID))),
            Some(("installed", Some(HUB_ID))),
            Some(("seeding", Some(HUB_ID))),
            Some(("fenced", Some(HUB_ID))),
            Some(("backfill_incomplete", Some(HUB_ID))),
            None,
            Some(("join_pending", Some(HUB_ID))),
            Some(("installed", None)),
        ];
        assert_eq!(entries.len(), expected.len());
        for (entry, expected_status) in entries.into_iter().zip(expected) {
            assert_eq!(entry["op"], "hub.move_status");
            let reply = serde_json::to_vec(&entry["reply"]).unwrap();
            if let Some((state, id)) = expected_status {
                assert_eq!(
                    serde_json::from_slice::<Value>(&request()).unwrap(),
                    json!({"method": entry["op"], "params": entry["request"]})
                );
                let decoded = decode(&reply).unwrap();
                assert_eq!(decoded.state, state);
                assert_eq!(decoded.installed_hub_id.as_deref(), id);
            } else {
                assert_eq!(entry["reply"]["code"], "invalid_params");
                assert!(decode(&reply).is_none());
            }
            let gate = HubGate::new(Arc::new(SampleReply(reply)));
            assert_eq!(
                gate.may_use_stream(Some(HUB_ID)).await,
                expected_status == Some(("installed", Some(HUB_ID)))
            );
        }
    }

    #[tokio::test]
    async fn installed_without_a_hub_id_does_not_open_the_gate() {
        let entry = entries()
            .pop()
            .expect("the final fixture entry is the installed state with no recorded hub");
        let status = &entry["reply"]["result"];
        assert_eq!(status["state"], "installed");
        assert_eq!(status.get("installed_hub_id"), Some(&Value::Null));
        let reply = serde_json::to_vec(&entry["reply"]).unwrap();
        let gate = HubGate::new(Arc::new(SampleReply(reply)));
        assert!(!gate.may_use_stream(Some(HUB_ID)).await);
        assert!(!gate.may_use_stream(None).await);
    }

    #[tokio::test]
    async fn unrecognized_missing_or_malformed_status_holds_and_unknown_members_are_ignored() {
        for reply in [
            "{ broken",
            r#"{"result":null}"#,
            r#"{"result":{"installed_hub_id":"hub"}}"#,
            r#"{"result":{"state":true,"installed_hub_id":"hub"}}"#,
            r#"{"result":{"state":"installed"}}"#,
            r#"{"result":{"state":"installed","installed_hub_id":""}}"#,
            r#"{"result":{"state":"installed","installed_hub_id":42}}"#,
            r#"{"result":{"state":"new_state","installed_hub_id":"hub"}}"#,
        ] {
            let gate = HubGate::new(Arc::new(SampleReply(reply.as_bytes().to_vec())));
            assert!(!gate.may_use_stream(Some("hub")).await, "{reply}");
        }
        let gate = HubGate::new(Arc::new(SampleReply(
            br#"{"result":{"state":"installed","installed_hub_id":"hub","moves_held":true,"hold_until_ms":1800700,"future_field":{}}}"#.to_vec(),
        )));
        assert!(gate.may_use_stream(Some("hub")).await);
        assert!(!gate.may_use_stream(Some("other hub")).await);
    }
}
