use super::*;
use mc_module::embedding::circuit_tests::without_auto_advance;

async fn start(dir: &std::path::Path, client: HostClient) -> Runner<InProcess> {
    ContextDb::create_for_tests(&dir.join(CONTEXT_DB)).unwrap();
    insert_memory(dir, 1, "The staging API listens on port 9000.");
    std::fs::write(
        dir.join("ARCHITECTURE.md"),
        "Staging sits on its own network.",
    )
    .unwrap();
    let records: Vec<Value> = serde_json::from_str(include_str!(
        "../../testdata/entorhinal-memory/pre-1.4/memory-context-v1/context-project.json"
    ))
    .unwrap();
    let mut result = records[0]["reply"]["result"].clone();
    result["domain"] = Value::Null;
    result["project_id"] = json!("pj-test");
    *client.entorhinal.lock().unwrap() = Some(result);
    let mut config = config("head", Kind::Anthropic, bound());
    config.view_in_setup = true;
    config.project = Some(mc_mock_runner::runner::Project {
        id: "pj-test".into(),
        root: dir.to_string_lossy().into_owned(),
    });
    let provider = in_process(
        client,
        &config,
        Settings::default(),
        Some(dir.to_owned()),
        false,
        |_| {},
    );
    Runner::start_with_message(config, "Fix the port.", provider)
        .await
        .unwrap()
}

#[tokio::test(start_paused = true)]
async fn first_view_in_setup_shows_the_head_and_keeps_its_bytes_for_the_next_request() {
    without_auto_advance(
        "Setup and two requests with project context",
        first_two_requests(),
    )
    .await;
}

async fn first_two_requests() {
    let dir = tempfile::tempdir().unwrap();
    let mut runner = start(dir.path(), HostClient::default()).await;
    assert_eq!(runner.host().applied_version(), Some(1));
    let head = head_texts(runner.host());
    assert!(head.0.contains("port 9000"), "{}", head.0);
    assert!(
        head.0.contains("Staging sits on its own network."),
        "{}",
        head.0
    );
    assert!(head.0.contains("Categories for `ctx_memory`"), "{}", head.0);
    let rendered = runner.host().rendered();
    assert!(rendered
        .iter()
        .any(|message| message.parts.iter().any(|part| message
            .wire_text(part)
            .is_some_and(|text| text.contains("Fix the port.")))));

    runner.play(&[read_file(8_000), answer()]).await;
    assert_clean(&runner);
    assert_eq!(views_requested_with(&runner), [Some(1), Some(1)]);
    assert_eq!(head_texts(runner.host()), head);
    let requests = &runner.report.requests;
    assert_eq!(
        requests[1].usage.cache_read_tokens,
        requests[0].usage.prompt_tokens
    );
    assert_eq!(*runner.provider().client.offered.lock().unwrap(), [1]);
}

#[tokio::test(start_paused = true)]
async fn first_view_in_setup_refusal_is_retried_after_the_first_reply_within_the_same_bound() {
    without_auto_advance("Setup and notices after a refusal", refused_offers()).await;
}

async fn refused_offers() {
    let dir = tempfile::tempdir().unwrap();
    let client = HostClient::default();
    *client.refuse_views.lock().unwrap() = 10;
    let mut runner = start(dir.path(), client.clone()).await;
    assert_eq!(*client.offered.lock().unwrap(), [1]);
    assert_eq!(runner.host().applied_version(), None);

    runner
        .play(&[
            answer(),
            user("Go on."),
            answer(),
            user("Thanks."),
            answer(),
        ])
        .await;
    assert_clean(&runner);
    assert_eq!(views_requested_with(&runner), [None, None, None]);
    assert_eq!(*client.offered.lock().unwrap(), [1, 2, 3]);
}
