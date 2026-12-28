//! Proposals as their readers see them: the app read, the two flow
//! operations, and the status every read checks.

use serde_json::{json, Value};

use super::*;
use crate::dreamer::tasks::maintain_docs::tests::{
    changed, replacement, Fixture, ARCHITECTURE, PROJECT,
};

/// A fixture with one pending proposal, and its id.
pub fn proposed() -> (Fixture, i64) {
    let fixture = Fixture::documented();
    changed(&fixture);
    let batch = fixture.batch();
    fixture.apply(&batch, &replacement());
    let id = fixture.pending().unwrap().id;
    (fixture, id)
}

/// Write the proposal's result, as a person or agent applying it does.
pub fn apply_by_hand(fixture: &Fixture) {
    fixture.repo.write(&[(
        "ARCHITECTURE.md",
        &ARCHITECTURE.replace(
            "The parser lives in src/parser.rs.",
            "The parser lives in src/parse/ now.",
        ),
    )]);
}

#[test]
fn a_status_follows_the_documents_hashes() {
    let (fixture, id) = proposed();
    let proposal = fixture.proposal(id);
    assert_eq!(judged(&proposal, &proposal.base), PENDING);
    assert_eq!(judged(&proposal, &proposal.result), APPLIED);
    assert_eq!(judged(&proposal, &[None, proposal.base[1].clone()]), STALE);
    assert_eq!(
        judged(&proposal, &[proposal.result[0].clone(), None]),
        STALE
    );
    // A checkout that is gone shows nothing: the proposal stays as it is.
    let mut gone = proposal.clone();
    gone.checkout = "/nonexistent/checkout".into();
    assert_eq!(refresh(&fixture.db, gone).unwrap().status, PENDING);
}

pub(crate) async fn flow_read(
    db: &ContextDb,
    project: &str,
    request: &Value,
) -> Result<Value, subc_protocol::ErrorBody> {
    flow_read_with(db, project, request, |_, _, _| Ok(false)).await
}

pub async fn flow_read_with(
    db: &ContextDb,
    project: &str,
    request: &Value,
    is_project_alias: impl Fn(&rusqlite::Connection, &str, &str) -> rusqlite::Result<bool>,
) -> Result<Value, subc_protocol::ErrorBody> {
    let head = "agent_alfonso";
    let reply = json!({"result": {"agents": [
        {"agentId": head, "role": "head", "project": {"id": project}}
    ]}});
    flow::handle(
        Some(db),
        request,
        Some(head),
        std::future::ready(heads::decode_answer(Some(Ok(
            serde_json::to_vec(&reply).unwrap()
        )))),
        is_project_alias,
    )
    .await
    .map_err(Into::into)
}

async fn events_get(fixture: &Fixture, params: Value) -> Result<Value, subc_protocol::ErrorBody> {
    flow_read(
        &fixture.db,
        PROJECT,
        &json!({"method": "events_get", "params": params}),
    )
    .await
}

async fn state(fixture: &Fixture, id: i64) -> String {
    flow_read(
        &fixture.db,
        PROJECT,
        &json!({"method": "docs_proposals.state", "params": {"proposal_id": id}}),
    )
    .await
    .unwrap()["result"]["state"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn events_get_serves_the_stored_body_in_every_state() {
    let (fixture, id) = proposed();
    let key = format!("{PROJECT}:{id}");
    let params = json!({"event_key": key, "event_name": "docs_proposal", "version": 1});
    let stored = fixture.proposal(id).body;
    let first = events_get(&fixture, params.clone()).await.unwrap();
    let reply = &first["result"];
    assert_eq!(reply["body"], stored.as_str());
    assert_eq!(reply["digest"], sha256(stored.as_bytes()));
    assert_eq!(reply["event_key"], key.as_str());
    assert_eq!(reply["event_name"], "docs_proposal");
    assert_eq!(reply["published_at"], Value::Null);
    let body: Value = serde_json::from_str(reply["body"].as_str().unwrap()).unwrap();
    assert_eq!(body["project_id"], PROJECT);
    assert_eq!(state(&fixture, id).await, "pending");
    // Applied: the state says so, and the body is the same bytes.
    apply_by_hand(&fixture);
    assert_eq!(state(&fixture, id).await, "applied");
    assert_eq!(events_get(&fixture, params.clone()).await.unwrap(), first);
    // Published: the time shows.
    fixture
        .db
        .with_connection(|conn| mark_published(conn, &by_id(conn, id)?.unwrap(), 42))
        .unwrap();
    assert_eq!(
        events_get(&fixture, params).await.unwrap()["result"]["published_at"],
        42
    );
}

#[test]
fn fleet_join_publish_ack_requires_both_the_sent_project_and_the_sent_body() {
    let (fixture, id) = proposed();
    let sent = fixture.proposal(id);
    fixture.db.with_connection(|conn| {
        conn.execute(
            "UPDATE docs_proposals SET project = 'pj-changed' WHERE id = ?1",
            [id],
        )
        .unwrap();
        mark_published(conn, &sent, 1).unwrap();
        assert_eq!(by_id(conn, id).unwrap().unwrap().published_at, None);

        conn.execute(
            "UPDATE docs_proposals SET project = ?2, body = '{}' WHERE id = ?1",
            params![id, sent.project],
        )
        .unwrap();
        mark_published(conn, &sent, 2).unwrap();
        let changed = by_id(conn, id).unwrap().unwrap();
        assert_eq!(changed.published_at, None);

        mark_published(conn, &changed, 3).unwrap();
        assert_eq!(by_id(conn, id).unwrap().unwrap().published_at, Some(3));
    });
}

#[tokio::test]
async fn events_get_refuses_an_unknown_key_name_or_version_alike() {
    let (fixture, id) = proposed();
    let key = format!("{PROJECT}:{id}");
    for params in [
        json!({"event_key": format!("{PROJECT}:999"), "event_name": "docs_proposal", "version": 1}),
        json!({"event_key": format!("pj-other:{id}"), "event_name": "docs_proposal", "version": 1}),
        json!({"event_key": "no-colon", "event_name": "docs_proposal", "version": 1}),
        json!({"event_key": key, "event_name": "review_findings", "version": 1}),
        json!({"event_key": key, "event_name": "docs_proposal", "version": 2}),
    ] {
        let refusal = events_get(&fixture, params.clone()).await.unwrap_err();
        assert_eq!(refusal.code, "event_not_visible", "{params}");
    }
    let refusal = events_get(&fixture, json!({"event_key": key}))
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "invalid_params");
    let refusal = flow_read(
        &fixture.db,
        PROJECT,
        &json!({"method": "docs_proposals.state", "params": {"proposal_id": 999}}),
    )
    .await
    .unwrap_err();
    assert_eq!(refusal.code, "event_not_visible");
}

#[tokio::test]
async fn a_dismissed_or_stale_proposal_keeps_its_body_and_says_its_state() {
    let (fixture, id) = proposed();
    fixture.db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        assert!(dismiss(&tx, id, 5).unwrap());
        assert!(!dismiss(&tx, id, 6).unwrap(), "only a pending one");
        tx.commit().unwrap();
    });
    assert_eq!(state(&fixture, id).await, "dismissed");
    let (fixture, id) = proposed();
    fixture
        .repo
        .write(&[("STRUCTURE.md", "# Structure\n\nOther.\n")]);
    assert_eq!(state(&fixture, id).await, "stale");
    assert!(!file::path(fixture.repo.path(), id).exists());
}
