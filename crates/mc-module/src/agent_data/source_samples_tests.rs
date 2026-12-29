//! Session-door size failures mapped by the real source service.

use super::*;

use crate::agent_data::sample_files as files;

async fn sample_source() -> Fixture {
    let fixture = Fixture::new();
    seed(&fixture.conn(), "sample-head", "content");
    fixture.bind("sample-head");
    fixture.settle("sample-head").await;
    fixture
}

pub(in super::super) async fn sample_snapshot_at(cut: &str, version: i64) -> snapshot::Encoded {
    let fixture = sample_source().await;
    fixture.prepare(cut, &["sample-head"]).await.unwrap();
    let session = key("sample-head");
    let file = source::snapshot_file(&fixture.db, cut, &source::session_ref(&session));
    let current = snapshot::decode(&std::fs::read(file).unwrap()).unwrap();
    // Neither 124 nor 125 changed carried rows. The published digests check
    // that writing the old headers recreates the actual exported payloads.
    snapshot::encode(&session, version, &current.rows)
}

#[tokio::test]
async fn agent_data_samples_v1_source() {
    let mut samples = files::Samples::default();
    let fixture = sample_source().await;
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
    samples.finish("source-");
}
