use mc_dreamer::docs_proposals::tests::{apply_by_hand, proposed};
use mc_dreamer::docs_proposals::APPLIED;
use mc_dreamer::dreamer::tasks::maintain_docs::tests::PROJECT;
use serde_json::{json, Value};

#[test]
fn the_app_read_shows_the_pending_proposal_and_then_nothing_once_applied() {
    let (fixture, id) = proposed();
    let params = json!({"project": PROJECT});
    let read = crate::app_read::docs::read(Some(&fixture.db), true, &params).unwrap();
    let proposal = &read["proposal"];
    assert_eq!(proposal["id"], id);
    assert_eq!(proposal["status"], "pending");
    assert_eq!(proposal["created_at_ms"], 1_700_000_000_000_i64);
    assert_eq!(proposal["documents"][0]["name"], "ARCHITECTURE.md");
    assert!(proposal["documents"][0]["diff"]
        .as_str()
        .unwrap()
        .contains("+The parser lives in src/parse/ now."));
    assert_eq!(
        proposal["documents"][0]["changes"],
        json!([{"action": "replace", "heading": "## Core", "reason": "src/parser.rs moved to src/parse/."}])
    );
    assert_eq!(proposal["dropped"], json!([]));
    assert_eq!(read["op"], "dreamer.docs_proposal");
    apply_by_hand(&fixture);
    let read = crate::app_read::docs::read(Some(&fixture.db), true, &params).unwrap();
    assert_eq!(read["proposal"], Value::Null);
    assert_eq!(fixture.proposal(id).status, APPLIED);
}

#[test]
fn the_app_read_refuses_an_unknown_project_and_unknown_fields() {
    let (fixture, _) = proposed();
    let refusal =
        crate::app_read::docs::read(Some(&fixture.db), false, &json!({"project": PROJECT}))
            .unwrap_err();
    assert_eq!(refusal.code, "project_unknown");
    let refusal = crate::app_read::docs::read(
        Some(&fixture.db),
        true,
        &json!({"project": PROJECT, "extra": 1}),
    )
    .unwrap_err();
    assert_eq!(refusal.code, "invalid_params");
    let read = crate::app_read::docs::read(Some(&fixture.db), true, &json!({"project": "pj-none"}))
        .unwrap();
    assert_eq!(read["proposal"], Value::Null);
}

pub(crate) async fn flow_read(
    db: &crate::context_db::ContextDb,
    project: &str,
    request: &Value,
) -> Result<Value, subc_protocol::ErrorBody> {
    mc_dreamer::docs_proposals::tests::flow_read_with(
        db,
        project,
        request,
        crate::legacy_projects::joins::is_project_alias,
    )
    .await
}
