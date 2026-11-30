//! Reading Entorhinal's answers: `agent.resolve`, `agent.sessions` and
//! `agent.fleet_identity`.

use serde_json::{json, Value};

use crate::client::EntorhinalRefusal;
use crate::retire::rows::Role;
use crate::retire::wire::{classify, decode_fleet, decode_sessions, ListedSession, Resolution};

fn records(text: &str) -> Vec<Value> {
    serde_json::from_str(text).unwrap()
}

fn reply(record: &Value) -> Option<Result<Vec<u8>, EntorhinalRefusal>> {
    Some(Ok(serde_json::to_vec(&record["reply"]).unwrap()))
}

#[test]
fn entorhinal_resolve_vectors_classify_as_their_status() {
    let resolve = records(include_str!(
        "../../testdata/entorhinal-retire-v1/agent-resolve.json"
    ));
    let expected = [
        Resolution::Live,
        Resolution::Live,
        Resolution::Deleted,
        Resolution::Unknown,
    ];
    for (record, expected) in resolve.iter().zip(expected) {
        let agent = record["request"]["agent_id"].as_str().unwrap();
        assert_eq!(classify(agent, reply(record)), expected, "{record}");
    }
    // The malformed-request refusals are no answer to act on.
    for record in &resolve[4..] {
        assert!(matches!(
            classify("agent_0000000000000001", reply(record)),
            Resolution::Failed(_)
        ));
    }
    let merged = records(include_str!(
        "../../testdata/entorhinal-retire-v1/agent-resolve-merged.json"
    ));
    assert_eq!(
        classify("agent_0000000000000601", reply(&merged[0])),
        Resolution::Merged("agent_0000000000000602".into())
    );
    assert_eq!(classify("agent_0000000000000602", reply(&merged[1])), Resolution::Live);
}

fn answer(result: Value) -> Option<Result<Vec<u8>, EntorhinalRefusal>> {
    Some(Ok(serde_json::to_vec(&json!({ "result": result })).unwrap()))
}

fn resolution(status: &str, gone: Value, merged_into: Value) -> Value {
    json!({"agent_id": "a1", "status": status, "gone": gone, "merged_into": merged_into,
           "generation": 3, "incarnation": "i"})
}

/// Only Entorhinal's whole record of a retired agent counts as retired;
/// every other answer, and every failure to answer, is acted on as nothing.
#[test]
fn only_a_consistent_retired_answer_is_deleted() {
    let deleted = json!({"reason": "deleted", "at": 5});
    assert_eq!(
        classify("a1", answer(resolution("retired", deleted.clone(), Value::Null))),
        Resolution::Deleted
    );
    let failed = |answer| matches!(classify("a1", answer), Resolution::Failed(_));
    // A gone answer that names another agent, or a status that disagrees.
    let mut other = resolution("retired", deleted.clone(), Value::Null);
    other["agent_id"] = "a2".into();
    assert!(failed(answer(other)));
    assert!(failed(answer(resolution("live", deleted.clone(), Value::Null))));
    assert!(failed(answer(resolution("retired", Value::Null, Value::Null))));
    // A reason this module does not know.
    assert!(failed(answer(resolution(
        "retired",
        json!({"reason": "archived", "at": 5}),
        Value::Null
    ))));
    // A status this module does not know.
    assert!(failed(answer(resolution("frozen", Value::Null, Value::Null))));
    // Merged without a successor, or into itself.
    assert!(failed(answer(resolution(
        "merged",
        json!({"reason": "merged", "at": 5}),
        Value::Null
    ))));
    assert!(failed(answer(resolution(
        "merged",
        json!({"reason": "merged", "at": 5}),
        "a1".into()
    ))));
    // No answer, a refusal, bytes that are not an answer.
    assert!(failed(None));
    assert!(failed(Some(Err(EntorhinalRefusal {
        code: "store_unavailable".into(),
        message: "busy".into(),
        detail: None,
    }))));
    assert!(failed(Some(Ok(b"not json".to_vec()))));
    assert!(failed(Some(Ok(b"[]".to_vec()))));
    assert_eq!(
        classify(
            "a1",
            Some(Err(EntorhinalRefusal {
                code: "unknown_agent".into(),
                message: "no such agent".into(),
                detail: None,
            }))
        ),
        Resolution::Unknown
    );
}

#[test]
fn entorhinal_sessions_vector_decodes() {
    let record = records(include_str!(
        "../../testdata/entorhinal-retire-v1/sessions-delegated.json"
    ))
    .into_iter()
    .find(|record| record["request"]["method"] == "agent.sessions")
    .unwrap();
    let page = decode_sessions(&serde_json::to_vec(&record["reply"]).unwrap()).unwrap();
    assert_eq!(
        page.sessions,
        [ListedSession {
            runner: Some("broca".into()),
            harness: "broca".into(),
            session: "delegated-session".into(),
            role: Role::Delegated,
        }]
    );
    assert_eq!(page.next_cursor, None);
}

#[test]
fn sessions_pages_read_only_what_a_retire_uses() {
    let bytes = |value: Value| serde_json::to_vec(&value).unwrap();
    let page = decode_sessions(&bytes(json!({"result": {
        "sessions": [
            {"runner": "thalamus", "harness": "opencode", "session": "s1", "extra": 1},
            {"runner": null, "harness": "pi", "session": "s2", "role": "delegated"},
            {"harness": "pi", "session": "s3", "role": "head"}
        ],
        "next_cursor": "c2",
        "incarnation": "i"
    }})))
    .unwrap();
    assert_eq!(page.next_cursor.as_deref(), Some("c2"));
    assert_eq!(
        page.sessions
            .iter()
            .map(|s| (s.runner.clone(), s.session.as_str(), s.role))
            .collect::<Vec<_>>(),
        [
            (Some("thalamus".into()), "s1", Role::Head),
            (None, "s2", Role::Delegated),
            (None, "s3", Role::Head),
        ]
    );
    // An absent next_cursor ends the list like a null one.
    let last = decode_sessions(&bytes(json!({"result": {"sessions": []}}))).unwrap();
    assert_eq!(last.next_cursor, None);
    // Broken answers fail the page.
    for broken in [
        json!({"result": {"sessions": [{"runner": "r", "harness": "pi"}]}}),
        json!({"result": {"sessions": [{"runner": "r", "session": "s"}]}}),
        json!({"result": {"sessions": [{"runner": 7, "harness": "pi", "session": "s"}]}}),
        json!({"result": {"sessions": {}}}),
        json!({"result": {"sessions": [], "next_cursor": 5}}),
        json!({"code": "not_found", "message": "no", "detail": null}),
        json!([]),
        json!("text"),
    ] {
        assert!(decode_sessions(&bytes(broken.clone())).is_err(), "{broken}");
    }
    assert!(decode_sessions(b"not json").is_err());
}

#[test]
fn entorhinal_fleet_vector_lists_its_agents() {
    let fleet = records(include_str!(
        "../../testdata/entorhinal-retire-v1/fleet-identity.json"
    ));
    let agents = decode_fleet(&serde_json::to_vec(&fleet[0]["reply"]).unwrap()).unwrap();
    assert_eq!(
        agents,
        ["agent_0000000000000001", "agent_0000000000000002", "agent_0000000000000003"]
    );
    // An unchanged answer lists none: the pass never sends a token.
    assert!(decode_fleet(&serde_json::to_vec(&fleet[1]["reply"]).unwrap()).is_err());
    assert!(decode_fleet(&serde_json::to_vec(&fleet[2]["reply"]).unwrap()).is_err());
}

#[test]
fn requests_name_the_operation_and_send_only_known_members() {
    use crate::retire::wire::SESSIONS_PAGE;
    // agent.sessions mirrors Entorhinal's params, which refuse unknown members.
    let body = serde_json::to_value(cortexkit_agent_identity::Request::new(
        "agent.sessions",
        json!({"agent_id": "a1", "limit": SESSIONS_PAGE}),
    ))
    .unwrap();
    assert_eq!(body["method"], "agent.sessions");
    assert_eq!(SESSIONS_PAGE, 500);
}
