use std::time::Duration;

use serde_json::{json, Value};
use subc_protocol::{Flags, Frame, FrameType, Priority, PROTOCOL_VERSION};
use subc_transport::{authenticate_server, connection_file, read_frame, write_frame};
use tokio::net::TcpListener;

use super::{CatalogAnswer, SharedConsumer};
use crate::spend::BudgetRoute;

const TIMEOUT: Duration = Duration::from_secs(5);

async fn tracker_with_catalog(
    capability_matches: Value,
    all_modules: Option<Value>,
) -> CatalogAnswer {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connection.json");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let info = connection_file::ConnectionInfo {
        schema: connection_file::SCHEMA_VERSION,
        wire_version: Some(PROTOCOL_VERSION),
        endpoints: vec![connection_file::Endpoint {
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
        }],
        key: connection_file::generate_key().unwrap(),
        daemon_id: connection_file::generate_daemon_id().unwrap(),
        pid: std::process::id(),
        daemon_ver: "0.25.47".into(),
    };
    connection_file::write_atomic(&path, &info).unwrap();
    let daemon = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        authenticate_server(
            &mut stream,
            &info.key,
            &info.daemon_id,
            &info.daemon_ver,
            TIMEOUT,
        )
        .await
        .unwrap();
        for (i, modules) in std::iter::once(capability_matches)
            .chain(all_modules)
            .enumerate()
        {
            let request = read_frame(&mut stream).await.unwrap().unwrap();
            assert_eq!(request.header.ty, FrameType::Request);
            assert_eq!(request.header.channel, 0);
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(body["op"], "catalog.list");
            if i == 0 {
                assert_eq!(
                    body["provides"],
                    cortexkit_role_budget::LIMITS_KNOWN_CAPABILITY
                );
            } else {
                assert!(body.get("provides").is_none());
            }
            let reply = Frame::build(
                FrameType::Response,
                Flags::new(false, Priority::Passive, false),
                0,
                0,
                request.header.corr,
                json!({
                    "op": "catalog.list", "generation": 4, "catalog_complete": true,
                    "modules": modules, "subc_ops": [],
                })
                .to_string()
                .into_bytes(),
            )
            .unwrap();
            write_frame(&mut stream, &reply).await.unwrap();
        }
    };
    let consumer = SharedConsumer::to(path);
    let (_, answer) =
        tokio::time::timeout(TIMEOUT, async { tokio::join!(daemon, consumer.tracker()) })
            .await
            .expect("the tracker lookup and its catalog replies should complete");
    answer.expect("a complete catalog should classify the tracker")
}

fn failed_module(id: &str) -> Value {
    json!({
        "module_id": id, "state": "failed", "configured_enabled": true,
        "ready": false, "roles": [], "control_ops": [],
    })
}

#[tokio::test]
async fn a_failed_tracker_keeps_its_previous_declaration_after_daemon_restart() {
    let mut entry = failed_module("astrocyte");
    entry["capabilities"] = json!({"provides": [cortexkit_role_budget::LIMITS_KNOWN_CAPABILITY]});
    assert_eq!(
        tracker_with_catalog(json!([entry]), None).await,
        CatalogAnswer::LimitsKnown
    );
}

#[tokio::test]
async fn a_failed_tracker_that_never_declared_never_kept_a_limit() {
    assert_eq!(
        tracker_with_catalog(json!([]), Some(json!([failed_module("astrocyte")]))).await,
        CatalogAnswer::CompleteWithoutProvider
    );
}

#[tokio::test]
async fn a_failed_unrelated_module_does_not_make_an_absent_tracker_unknown() {
    assert_eq!(
        tracker_with_catalog(json!([]), Some(json!([failed_module("unrelated")]))).await,
        CatalogAnswer::CompleteWithoutProvider
    );
}
