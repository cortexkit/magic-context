//! Session-door size failures mapped by the real source service.

use super::*;

use crate::agent_data::sample_files as files;

#[tokio::test]
async fn agent_data_samples_v1_source() {
    let mut samples = files::Samples::default();
    let fixture = Fixture::new();
    seed(&fixture.conn(), "sample-head", "content");
    fixture.bind("sample-head");
    fixture.settle("sample-head").await;
    let params = cut_params(CUT, &["sample-head"]);
    samples.request("source-prepare", "agent_data.prepare", params.clone());
    let prepared = fixture.prepare(CUT, &["sample-head"]).await.unwrap();
    samples.reply("source-prepare", "prepare", &prepared);
    for code in ["record_too_large", "response_too_large"] {
        fixture.door().admit_refusals = vec![(code, false)];
        let name = format!("source-export-{code}");
        samples.request(&name, "agent_data.export", params.clone());
        let refusal = fixture.export(CUT, &["sample-head"]).await.unwrap_err();
        assert_eq!(refusal.code, RefusalCode::ParticipantFailed);
        assert_eq!(
            refusal.detail.as_ref().unwrap()["reason"],
            format!("session_door:{code} at prepared")
        );
        samples.refusal(&name, &serde_json::to_value(refusal).unwrap());
    }
    // A chat the source records an agent for travels in the snapshot format
    // that names it.
    let fixture = Fixture::new();
    seed(&fixture.conn(), "sample-agent-head", "content");
    fixture
        .conn()
        .execute(
            "INSERT INTO session_agent (runner, harness, session, agent_id, role, first_seen_at)
             VALUES (?1, ?2, 'sample-agent-head', 'agent_0000000000000101', 'head', 1)",
            rusqlite::params![RUNNER, HARNESS],
        )
        .unwrap();
    fixture.bind("sample-agent-head");
    fixture.settle("sample-agent-head").await;
    let params = cut_params(CUT, &["sample-agent-head"]);
    samples.request("source-prepare-agent", "agent_data.prepare", params);
    let prepared = fixture.prepare(CUT, &["sample-agent-head"]).await.unwrap();
    assert!(
        prepared
            .to_string()
            .contains("mc-agent-data-session/2+context.db/"),
        "{prepared}"
    );
    samples.reply("source-prepare-agent", "prepare", &prepared);
    samples.finish("source-");
}
