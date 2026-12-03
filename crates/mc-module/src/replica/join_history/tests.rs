use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::*;
use crate::replica::join_status::Kind;

const HISTORY: &[u8] =
    include_bytes!("../../../testdata/entorhinal-hub-join-v1.2/join-history.json");
const SUMS: &[u8] = include_bytes!("../../../testdata/entorhinal-hub-join-v1.2/SHA256SUMS");

#[test]
fn join_history_samples_pin_every_recorded_reply_and_decode_all_five_cases() {
    assert_eq!(
        format!("{:x}", Sha256::digest(SUMS)),
        "56045c555ba8a6f5797aade7c3ed17f9c2ab8dd0008d2d15bd8c0fce560115d9"
    );
    let checksum = format!("{:x}  join-history.json", Sha256::digest(HISTORY));
    assert!(std::str::from_utf8(SUMS)
        .unwrap()
        .lines()
        .any(|line| line == checksum));
    let examples: Vec<Value> = serde_json::from_slice(HISTORY).unwrap();
    let decoded: Vec<_> = examples
        .iter()
        .map(|sample| {
            assert_eq!(sample["op"], OP);
            assert_eq!(sample["request"], json!({}));
            let joins = decode(&serde_json::to_vec(&sample["reply"]).unwrap()).unwrap();
            assert_eq!(
                serde_json::to_value(&joins).unwrap(),
                sample["reply"]["result"]["joins"]
            );
            joins
        })
        .collect();
    assert_eq!(examples.len(), 5);
    assert!(decoded[0].is_empty());
    assert!(decoded[1][0].id_changes.is_empty());
    assert_eq!(
        decoded[2][0]
            .id_changes
            .iter()
            .map(|pair| pair.kind)
            .collect::<Vec<_>>(),
        [Kind::Project, Kind::Agent]
    );
    assert_eq!(decoded[3], decoded[4]);
    assert_eq!(
        decoded[4].iter().map(|join| join.seq).collect::<Vec<_>>(),
        [1, 2]
    );
}

#[test]
fn join_history_unknown_members_missing_members_and_bad_order_are_unknown() {
    let examples: Vec<Value> = serde_json::from_slice(HISTORY).unwrap();
    let complete = examples[3]["reply"].clone();
    for (where_, member) in [
        ("", "result"),
        ("/result", "incarnation"),
        ("/result", "joins"),
        ("/result/joins/0", "seq"),
        ("/result/joins/0", "done_at_ms"),
        ("/result/joins/0", "hub_id"),
        ("/result/joins/0", "id_changes"),
        ("/result/joins/0/id_changes/0", "kind"),
        ("/result/joins/0/id_changes/0", "old_id"),
        ("/result/joins/0/id_changes/0", "new_id"),
    ] {
        let mut missing = complete.clone();
        missing
            .pointer_mut(where_)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove(member)
            .unwrap();
        assert_eq!(
            decode(&serde_json::to_vec(&missing).unwrap()),
            None,
            "{missing}"
        );
        let mut extra = complete.clone();
        extra
            .pointer_mut(where_)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert("future".into(), json!(true));
        assert_eq!(
            decode(&serde_json::to_vec(&extra).unwrap()),
            None,
            "{extra}"
        );
    }
    let mut reversed = complete.clone();
    reversed["result"]["joins"]
        .as_array_mut()
        .unwrap()
        .reverse();
    assert_eq!(decode(&serde_json::to_vec(&reversed).unwrap()), None);
    let mut duplicate = complete.clone();
    duplicate["result"]["joins"][1]["seq"] = json!(1);
    assert_eq!(decode(&serde_json::to_vec(&duplicate).unwrap()), None);
    let mut invalid_pair = complete;
    invalid_pair["result"]["joins"][0]["id_changes"][0]["new_id"] = json!("");
    assert_eq!(decode(&serde_json::to_vec(&invalid_pair).unwrap()), None);
    assert_eq!(decode(b"invalid JSON"), None);
}

fn history_reply(changes: &[Value]) -> Vec<u8> {
    serde_json::to_vec(&json!({"result": {"incarnation": "run", "joins": [{
        "seq": 1, "hub_id": "hub", "done_at_ms": 7, "id_changes": changes
    }]}}))
    .unwrap()
}

#[test]
fn join_history_agent_name_is_not_an_id_change() {
    let reply = history_reply(&[
        json!({"kind": "project", "old_id": "p1", "new_id": "p2"}),
        json!({"kind": "agent_name", "agent_id": "a3", "old_name": "Reader", "new_name": "Reader 2"}),
        json!({"kind": "agent", "old_id": "a1", "new_id": "a2"}),
    ]);
    let joins = decode(&reply).unwrap();
    assert_eq!(
        serde_json::to_value(&joins[0].id_changes).unwrap(),
        json!([
            {"kind": "project", "old_id": "p1", "new_id": "p2"},
            {"kind": "agent", "old_id": "a1", "new_id": "a2"}
        ])
    );
}

#[test]
fn join_history_rejects_malformed_agent_name_entries() {
    let entry = json!({"kind": "agent_name", "agent_id": "a3", "old_name": "Reader", "new_name": "Reader 2"});
    for member in ["agent_id", "old_name", "new_name"] {
        let mut missing = entry.clone();
        missing.as_object_mut().unwrap().remove(member).unwrap();
        assert_eq!(decode(&history_reply(&[missing])), None, "missing {member}");
        for invalid in [json!(""), Value::Null] {
            let mut malformed = entry.clone();
            malformed[member] = invalid;
            assert_eq!(
                decode(&history_reply(std::slice::from_ref(&malformed))),
                None,
                "{malformed}"
            );
        }
    }
    let mut equal = entry.clone();
    equal["new_name"] = equal["old_name"].clone();
    assert_eq!(decode(&history_reply(&[equal])), None);
    let mut extra = entry;
    extra["future"] = json!(true);
    assert_eq!(decode(&history_reply(&[extra])), None);
}

#[test]
fn join_history_rejects_new_change_kind() {
    let reply = history_reply(&[json!({"kind": "something_new", "old_id": "a1", "new_id": "a2"})]);
    assert_eq!(decode(&reply), None);
}

#[test]
fn join_history_v13_samples_pin_and_decode_agent_names() {
    let recording =
        include_bytes!("../../../testdata/entorhinal-hub-join-v1.3/join-history-agent-names.json");
    let sums = include_str!("../../../testdata/entorhinal-hub-join-v1.3/SHA256SUMS");
    assert_eq!(
        format!("{:x}", Sha256::digest(sums)),
        "956842c5a47c550e1935a8762b823f21dd915dcd0fad74cbeee8f9ddc43ea90e"
    );
    let checksum = format!(
        "{:x}  join-history-agent-names.json",
        Sha256::digest(recording)
    );
    assert!(sums.lines().any(|line| line == checksum));

    let [sample]: [Value; 1] = serde_json::from_slice(recording).unwrap();
    assert_eq!(sample["op"], OP);
    assert_eq!(sample["request"], json!({}));
    let joins = decode(&serde_json::to_vec(&sample["reply"]).unwrap()).unwrap();
    assert_eq!(
        serde_json::to_value(&joins).unwrap(),
        json!([
            {"seq": 1, "hub_id": "cd".repeat(32), "done_at_ms": 700, "id_changes": [
                {"kind": "project", "old_id": "pj-0000000000000001", "new_id": "pj-0000000000000002"},
                {"kind": "agent", "old_id": "agent_000000000000000a", "new_id": "agent_0000000000000014"}
            ]},
            {"seq": 2, "hub_id": "ef".repeat(32), "done_at_ms": 700, "id_changes": []}
        ])
    );
}

#[test]
fn join_history_warns_once_per_observer_even_if_the_conflict_changes() {
    let conn = ContextDb::fresh_in_memory();
    let observer = Observation::default();
    let missing = Some(Divergence {
        seq: 1,
        form: Form::Missing,
    });
    let changed = Some(Divergence {
        seq: 2,
        form: Form::DifferentStamp,
    });
    let ((), text) = crate::test_log::logged(|| {
        observer.update(&conn, missing);
        observer.update(&conn, missing);
        observer.update(&conn, changed);
        observer.update(&conn, None);
        observer.update(&conn, changed);
        Observation::default().update(&conn, changed);
    });
    assert_eq!(
        text.matches("its store may have been restored").count(),
        2,
        "{text}"
    );
}
