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
fn join_status_distinguishes_inactive_in_progress_and_finished_stamps() {
    let entries: Vec<Value> = serde_json::from_slice(STATUS).unwrap();
    let statuses: Vec<_> = entries
        .iter()
        .map(|entry| {
            assert_eq!(
                serde_json::from_slice::<Value>(&request(OP)).unwrap(),
                json!({"method": entry["op"], "params": entry["request"]})
            );
            decode(&serde_json::to_vec(&entry["reply"]).unwrap())
        })
        .collect();
    assert_eq!(
        statuses,
        [
            Some(JoinStatus::Inactive),
            Some(JoinStatus::InProgress),
            Some(JoinStatus::InProgress),
            Some(JoinStatus::Done {
                hub_id: "cd".repeat(32),
                done_at_ms: 700,
            }),
        ]
    );
}

#[tokio::test]
async fn join_status_failed_call_is_unknown() {
    let reply = read_reply(
        async { Ok::<_, ()>(()) },
        |()| async { Err::<Vec<u8>, _>("connection closed") },
        decode,
    )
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
    assert!(matches!(decode(reply), Some(JoinStatus::Done { .. })));
}

fn done_reply(changes: &[Value]) -> Vec<u8> {
    serde_json::to_vec(&json!({"result": {
        "state": "done", "hub_id": "hub", "done_at_ms": 7, "id_changes": changes
    }}))
    .unwrap()
}

#[test]
fn join_status_agent_name_is_not_an_id_change() {
    let reply = done_reply(&[
        json!({"kind": "project", "old_id": "p1", "new_id": "p2", "future": {}}),
        json!({"kind": "agent_name", "agent_id": "a3", "old_name": "Reader", "new_name": "Reader 2", "future": true}),
        json!({"kind": "agent", "old_id": "a1", "new_id": "a2"}),
    ]);
    assert_eq!(
        decode(&reply),
        Some(JoinStatus::Done {
            hub_id: "hub".into(),
            done_at_ms: 7
        })
    );
    let status = serde_json::from_slice::<Reply>(&reply).unwrap().result;
    assert_eq!(
        serde_json::to_value(status.id_changes.unwrap()).unwrap(),
        json!([
            {"kind": "project", "old_id": "p1", "new_id": "p2"},
            {"kind": "agent", "old_id": "a1", "new_id": "a2"}
        ])
    );
}

#[test]
fn join_status_rejects_malformed_agent_name_entries() {
    let entry = json!({"kind": "agent_name", "agent_id": "a3", "old_name": "Reader", "new_name": "Reader 2"});
    for member in ["agent_id", "old_name", "new_name"] {
        let mut missing = entry.clone();
        missing.as_object_mut().unwrap().remove(member).unwrap();
        assert_eq!(decode(&done_reply(&[missing])), None, "missing {member}");
        for invalid in [json!(""), Value::Null] {
            let mut malformed = entry.clone();
            malformed[member] = invalid;
            assert_eq!(
                decode(&done_reply(std::slice::from_ref(&malformed))),
                None,
                "{malformed}"
            );
        }
    }
    let mut equal = entry;
    equal["new_name"] = equal["old_name"].clone();
    assert_eq!(decode(&done_reply(&[equal])), None);
}

#[test]
fn join_status_rejects_new_change_kind() {
    let reply = done_reply(&[json!({"kind": "something_new", "old_id": "a1", "new_id": "a2"})]);
    assert_eq!(decode(&reply), None);
}

#[test]
fn join_status_v13_samples_pin_and_decode_agent_names() {
    let recording =
        include_bytes!("../../../testdata/entorhinal-hub-join-v1.3/join-status-agent-names.json");
    let sums = include_str!("../../../testdata/entorhinal-hub-join-v1.3/SHA256SUMS");
    assert_eq!(
        format!("{:x}", Sha256::digest(sums)),
        "956842c5a47c550e1935a8762b823f21dd915dcd0fad74cbeee8f9ddc43ea90e"
    );
    let checksum = format!(
        "{:x}  join-status-agent-names.json",
        Sha256::digest(recording)
    );
    assert!(sums.lines().any(|line| line == checksum));

    let samples: Vec<Value> = serde_json::from_slice(recording).unwrap();
    assert_eq!(samples.len(), 2);
    let rekeys = json!([
        {"kind": "project", "old_id": "pj-0000000000000001", "new_id": "pj-0000000000000002"},
        {"kind": "agent", "old_id": "agent_000000000000000a", "new_id": "agent_0000000000000014"}
    ]);
    for (sample, (hub, expected)) in samples.iter().zip([("cd", rekeys), ("ef", json!([]))]) {
        assert_eq!(
            serde_json::from_slice::<Value>(&request(OP)).unwrap(),
            json!({"method": sample["op"], "params": sample["request"]})
        );
        let reply = serde_json::to_vec(&sample["reply"]).unwrap();
        assert_eq!(
            decode(&reply),
            Some(JoinStatus::Done {
                hub_id: hub.repeat(32),
                done_at_ms: 700
            })
        );
        let status = serde_json::from_slice::<Reply>(&reply).unwrap().result;
        assert_eq!(
            serde_json::to_value(status.id_changes.unwrap()).unwrap(),
            expected
        );
    }
}
