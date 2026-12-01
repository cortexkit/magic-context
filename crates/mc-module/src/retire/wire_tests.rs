//! Reading Entorhinal's answers: `agent.resolve` and `agent.sessions`.

use serde_json::{json, Value};

use crate::client::EntorhinalRefusal;
use crate::retire::rows::Role;
use crate::retire::wire::{classify, decode_sessions, ListedSession, Resolution};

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
    assert_eq!(
        classify("agent_0000000000000602", reply(&merged[1])),
        Resolution::Live
    );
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
        classify(
            "a1",
            answer(resolution("retired", deleted.clone(), Value::Null))
        ),
        Resolution::Deleted
    );
    let failed = |answer| matches!(classify("a1", answer), Resolution::Failed(_));
    // A gone answer that names another agent, or a status that disagrees.
    let mut other = resolution("retired", deleted.clone(), Value::Null);
    other["agent_id"] = "a2".into();
    assert!(failed(answer(other)));
    assert!(failed(answer(resolution(
        "live",
        deleted.clone(),
        Value::Null
    ))));
    assert!(failed(answer(resolution(
        "retired",
        Value::Null,
        Value::Null
    ))));
    // A reason this module does not know.
    assert!(failed(answer(resolution(
        "retired",
        json!({"reason": "archived", "at": 5}),
        Value::Null
    ))));
    // A status this module does not know.
    assert!(failed(answer(resolution(
        "frozen",
        Value::Null,
        Value::Null
    ))));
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
            harness: Some("broca".into()),
            session: Some("delegated-session".into()),
            role: Role::Delegated,
        }]
    );
    assert_eq!(page.next_cursor, None);
}

/// Every recorded `agent.sessions` answer of the registry's
/// `agent-sessions-v1.16` tag decodes: null runners, a remote holder, an
/// ended session, both roles, and the two pages of a paged list.
#[test]
fn entorhinal_sessions_list_vectors_decode() {
    let pages = |text: &str| -> Vec<super::super::wire::SessionsPage> {
        records(text)
            .into_iter()
            .filter(|record| record["request"]["method"] == "agent.sessions")
            .filter(|record| record["reply"].get("result").is_some())
            .map(|record| decode_sessions(&serde_json::to_vec(&record["reply"]).unwrap()).unwrap())
            .collect()
    };
    let summary = |page: &super::super::wire::SessionsPage| {
        page.sessions
            .iter()
            .map(|s| (s.runner.clone(), s.session.clone().unwrap(), s.role))
            .collect::<Vec<_>>()
    };
    let head_runners = pages(include_str!(
        "../../testdata/entorhinal-retire-v1/sessions-head-runners.json"
    ));
    assert_eq!(
        summary(&head_runners[0]),
        [
            (None, "head-core-plugin".to_owned(), Role::Head),
            (
                Some("thalamus-harness".into()),
                "head-thalamus".to_owned(),
                Role::Head
            ),
        ]
    );
    let held_on = pages(include_str!(
        "../../testdata/entorhinal-retire-v1/sessions-held-on.json"
    ));
    assert_eq!(held_on[0].sessions.len(), 3);
    assert_eq!(held_on[0].sessions[2].runner, None);
    let roles = pages(include_str!(
        "../../testdata/entorhinal-retire-v1/sessions-open-roles.json"
    ));
    assert_eq!(
        roles[0].sessions.iter().map(|s| s.role).collect::<Vec<_>>(),
        [Role::Delegated, Role::Head]
    );
    let open = pages(include_str!(
        "../../testdata/entorhinal-retire-v1/sessions-open.json"
    ));
    assert_eq!(open.len(), 2);
    assert!(open[0].next_cursor.is_some());
    assert_eq!(open[1].next_cursor, None);
}

fn row(runner: Value, harness: Value, session: Value, role: Option<&str>) -> Value {
    let mut row = json!({"runner": runner, "harness": harness, "session": session,
        "ref_kind": "pi-session", "ref": "r", "project_root": null, "registered_at_ms": 1,
        "ended_at_ms": null, "liveness": "unknown", "network": "unknown", "extra": 1});
    if let Some(role) = role {
        row["role"] = role.into();
    }
    row
}

#[test]
fn sessions_pages_read_only_what_a_retire_uses() {
    let bytes = |value: Value| serde_json::to_vec(&value).unwrap();
    let page = decode_sessions(&bytes(json!({"result": {
        "sessions": [
            row("thalamus".into(), "opencode".into(), "s1".into(), None),
            row(Value::Null, "pi".into(), "s2".into(), Some("delegated")),
            row(Value::Null, Value::Null, "s3".into(), None),
            row("thalamus".into(), "pi".into(), Value::Null, None),
        ],
        "next_cursor": "c2",
        "incarnation": "i"
    }})))
    .unwrap();
    assert_eq!(page.next_cursor.as_deref(), Some("c2"));
    assert_eq!(
        page.sessions
            .iter()
            .map(|s| (
                s.runner.clone(),
                s.harness.clone(),
                s.session.clone(),
                s.role
            ))
            .collect::<Vec<_>>(),
        [
            (
                Some("thalamus".into()),
                Some("opencode".into()),
                Some("s1".into()),
                Role::Head
            ),
            (None, Some("pi".into()), Some("s2".into()), Role::Delegated),
            (None, None, Some("s3".into()), Role::Head),
            (Some("thalamus".into()), Some("pi".into()), None, Role::Head),
        ]
    );
    // A null next_cursor ends the list.
    let last = decode_sessions(&bytes(
        json!({"result": {"sessions": [], "next_cursor": null, "incarnation": "i"}}),
    ))
    .unwrap();
    assert_eq!(last.next_cursor, None);
    // Answers that do not decode as the typed reply fail the page.
    let mut no_ref = row("r".into(), "pi".into(), "s".into(), None);
    no_ref.as_object_mut().unwrap().remove("ref");
    for broken in [
        json!({"result": {"sessions": [no_ref], "next_cursor": null, "incarnation": "i"}}),
        json!({"result": {"sessions": [row(7.into(), "pi".into(), "s".into(), None)], "next_cursor": null, "incarnation": "i"}}),
        json!({"result": {"sessions": {}, "next_cursor": null, "incarnation": "i"}}),
        json!({"result": {"sessions": [], "next_cursor": 5, "incarnation": "i"}}),
        json!({"code": "not_found", "message": "no", "detail": null}),
        json!([]),
        json!("text"),
    ] {
        assert!(decode_sessions(&bytes(broken.clone())).is_err(), "{broken}");
    }
    assert!(decode_sessions(b"not json").is_err());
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

/// Every record of Entorhinal's `agent.list` samples decodes through the
/// typed reply: the three `include_gone` pages chain to a complete read
/// naming the retired and merged agents, and each refusal fails its page.
#[tokio::test]
async fn entorhinal_list_vectors_decode_and_page_to_a_complete_read() {
    use crate::retire::wire::{decode_list, read_list, ListedGone};
    let records = records(include_str!(
        "../../testdata/entorhinal-retire-v1/agent-list-include-gone.json"
    ));
    assert_eq!(records.len(), 8);
    for record in &records[3..] {
        let decoded = decode_list(&serde_json::to_vec(&record["reply"]).unwrap());
        if record["reply"].get("result").is_some() {
            // A page read without include_gone names no gone agent.
            assert!(decoded.unwrap().gone.is_empty(), "{record}");
        } else {
            assert!(decoded.is_err(), "{record}");
        }
    }
    let pages: Vec<Value> = records[..3].to_vec();
    let (gone, skipped) = read_list(|cursor| {
        let page = pages
            .iter()
            .find(|record| record["request"]["cursor"].as_str() == cursor.as_deref())
            .map(|record| Ok(serde_json::to_vec(&record["reply"]).unwrap()));
        async move { page }
    })
    .await
    .unwrap();
    assert_eq!(skipped, 0);
    assert!(
        gone.contains(&("agent_0000000000000703".into(), ListedGone::Deleted)),
        "{gone:?}"
    );
    assert!(
        gone.iter()
            .any(|(_, why)| matches!(why, ListedGone::Merged(_))),
        "{gone:?}"
    );
}

/// A read is complete only to a page without `next_cursor`: a page that
/// fails, a refusal, no answer, a `next_cursor` of null or a repeated
/// cursor fails the whole read. An entry with a reason this build does not
/// know is skipped and counted.
#[tokio::test]
async fn an_incomplete_list_read_is_unavailable_and_unknown_reasons_are_skipped() {
    use crate::retire::wire::{decode_list, read_list};
    let page = |gone: Value, next: Option<Value>| {
        let mut result = json!({"agents": [], "generation": 1, "incarnation": "i", "gone": gone});
        if let Some(next) = next {
            result["next_cursor"] = next;
        }
        serde_json::to_vec(&json!({"result": result})).unwrap()
    };
    let first = page(
        json!([{"agent_id": "a1", "gone": {"at": 1, "reason": "deleted"}}]),
        Some(json!("c1")),
    );
    // The second page never comes.
    let missing = read_list(|cursor| {
        let first = first.clone();
        async move { cursor.is_none().then_some(Ok(first)) }
    })
    .await;
    assert!(missing.is_err());
    // A refusal of the second page.
    let refused = read_list(|cursor| {
        let first = first.clone();
        async move {
            Some(match cursor {
                None => Ok(first),
                Some(_) => Err(EntorhinalRefusal {
                    code: "invalid_cursor".into(),
                    message: "bad".into(),
                    detail: None,
                }),
            })
        }
    })
    .await;
    assert!(refused.is_err());
    // The same cursor again.
    let looping = read_list(|_| {
        let first = first.clone();
        async move { Some(Ok(first)) }
    })
    .await;
    assert!(looping.is_err());
    // A next_cursor of null does not decode.
    assert!(decode_list(&page(json!([]), Some(Value::Null))).is_err());
    // A reason this build does not know, and a merge naming no agent.
    let odd = decode_list(&page(
        json!([
            {"agent_id": "a1", "gone": {"at": 1, "reason": "archived_forever"}},
            {"agent_id": "a2", "gone": {"at": 1, "reason": "merged"}},
            {"agent_id": "a3", "gone": {"at": 1, "reason": "deleted"}},
        ]),
        None,
    ))
    .unwrap();
    assert_eq!(odd.skipped, 2);
    assert_eq!(odd.gone.len(), 1);
}
