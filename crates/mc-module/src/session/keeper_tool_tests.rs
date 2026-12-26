use super::*;
use crate::config::ToolOptions;
use serde_json::json;

const NO_KEEPER: &str = "The project's memory pack does not enable a keeper task.";

#[tokio::test]
async fn keeper_answers_refuse_a_listed_project_whose_pack_has_no_keeper() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = head_bytes_tests::head(dir.path());
    let (_, client, ..) = fixture();
    let mut context = crate::memory_profile::desk_tests::context();
    context.project_id = Some("own".into());
    session.set_memory_context(context);
    let dreamer = crate::dreamer::engine::Settings {
        keeper_projects: Some(vec!["own".into()]),
        ..Default::default()
    };

    for (action, ids, refusal) in [
        ("accept", json!([3, 5]), NO_KEEPER),
        ("keep", json!([3]), NO_KEEPER),
        // Declining a proposal from an earlier pack isn't held up by the
        // present one; here only the number is wrong.
        (
            "keep",
            json!([3, 5]),
            "Error: Proposal 5 is not the open proposal for memory 3.",
        ),
    ] {
        let error = session
            .tool_timed(
                &client,
                &settings,
                "ctx_memory",
                &json!({"action": action, "ids": ids, "content": ""}),
                ToolOptions {
                    fork: false,
                    dreamer: Some(&dreamer),
                },
                &mut crate::tool_timing::ToolTiming::new(std::time::Instant::now()),
            )
            .await
            .unwrap_err();
        assert_eq!(error, refusal);
    }
}
