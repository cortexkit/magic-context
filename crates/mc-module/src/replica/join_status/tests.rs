use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::*;

const STATUS: &[u8] = include_bytes!("../../../testdata/entorhinal-hub-join-v1/join-status.json");
const SUMS: &[u8] = include_bytes!("../../../testdata/entorhinal-hub-join-v1/SHA256SUMS");

#[test]
fn join_status_sample_matches_the_recording() {
    assert_eq!(
        format!("{:x}", Sha256::digest(SUMS)),
        "cb1c8feca6ad9fc14d6009857077758b38596b52573e752a10005cf644240099"
    );
    let checksum = format!("{:x}  join-status.json", Sha256::digest(STATUS));
    assert!(std::str::from_utf8(SUMS)
        .unwrap()
        .lines()
        .any(|line| line == checksum));
}

#[test]
fn join_status_reads_only_finished_changes_from_the_recorded_replies() {
    let entries: Vec<Value> = serde_json::from_slice(STATUS).unwrap();
    let statuses: Vec<_> = entries
        .iter()
        .map(|entry| {
            assert_eq!(
                serde_json::from_slice::<Value>(&request()).unwrap(),
                json!({"method": entry["op"], "params": entry["request"]})
            );
            decode(&serde_json::to_vec(&entry["reply"]).unwrap())
        })
        .collect();
    assert_eq!(
        statuses,
        [
            Some(JoinStatus::Inactive),
            Some(JoinStatus::Inactive),
            Some(JoinStatus::Inactive),
            Some(JoinStatus::Done(FinishedJoin {
                hub_id: "cd".repeat(32),
                done_at_ms: 700,
                id_changes: vec![
                    IdChange {
                        kind: Kind::Project,
                        old_id: "pj-0000000000000001".into(),
                        new_id: "pj-0000000000000002".into(),
                    },
                    IdChange {
                        kind: Kind::Agent,
                        old_id: "agent_000000000000000a".into(),
                        new_id: "agent_0000000000000014".into(),
                    },
                ],
            })),
        ]
    );
}

#[tokio::test]
async fn join_status_failed_call_is_unknown() {
    let reply = read_status(async { Ok::<_, ()>(()) }, |()| async {
        Err::<Vec<u8>, _>("connection closed")
    })
    .await;
    assert_eq!(reply, None);
}

#[test]
fn join_status_rejects_unknown_incomplete_or_unreadable_replies() {
    for reply in [
        "{ broken",
        r#"{"result":null}"#,
        r#"{"result":{"state":"future"}}"#,
        r#"{"result":{"state":"done","done_at_ms":7,"id_changes":[]}}"#,
        r#"{"result":{"state":"done","hub_id":"hub","id_changes":[]}}"#,
        r#"{"result":{"state":"done","hub_id":"hub","done_at_ms":7}}"#,
        r#"{"result":{"state":"done","hub_id":"hub","done_at_ms":7,"id_changes":[{"kind":"workspace","old_id":"a","new_id":"b"}]}}"#,
        r#"{"result":{"state":"done","hub_id":"hub","done_at_ms":7,"id_changes":[{"kind":"agent","old_id":"a"}]}}"#,
        r#"{"result":{"state":"none","id_changes":[{"kind":"workspace","old_id":"a","new_id":"b"}]}}"#,
        r#"{"result":{"state":"done","hub_id":"hub","done_at_ms":7,"id_changes":[{"kind":"agent","old_id":"a","new_id":"a"}]}}"#,
        r#"{"code":"transport_unavailable"}"#,
    ] {
        assert_eq!(decode(reply.as_bytes()), None, "{reply}");
    }
    let reply = br#"{"result":{"state":"done","hub_id":"hub","done_at_ms":7,"id_changes":[],"future":{"state":null}}}"#;
    assert!(matches!(decode(reply), Some(JoinStatus::Done(_))));
}
