use super::*;
use crate::embedding::synapse::{Link, Refusal};
use crate::ports_joined_tests::synapse as embeddings;
use embeddings::DEFAULT_MODEL;

const NO_MEANING: &str = "Matched by words only: meaning search is not available on this computer.";
const MEANING_TIMEOUT: &str =
    "Matched by words only: the meaning search provider did not answer in time.";
const MEANING_FAILED: &str =
    "Matched by words only: the meaning search provider refused or failed.";
const BAD_REMOTE: &str =
    "Matched by words only: the remote meaning search service is not set up correctly.";

fn no_results(query: &str) -> String {
    format!(
        "No results found for \"{query}\" across notes, memories, primers, git commits, or message history."
    )
}

fn settings(embedding: Value) -> Settings {
    crate::config::resolve_for_test(
        json!({"embedding": embedding, "rerank": {"provider": "off"}}),
        json!({}),
        "test/model",
        64000,
    )
}

async fn search(
    session: &mut Session,
    client: &Modules,
    settings: &Settings,
    input: &Value,
) -> String {
    session
        .tool(client, settings, "ctx_search", input)
        .await
        .unwrap()
}

#[tokio::test]
async fn embedding_off_preserves_answer_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = search_session(dir.path());
    let client = Modules::serving("notices-embedding-off", 'a');
    let settings = settings(json!({"provider": "off"}));
    assert!(settings.embedding.is_none());
    let input = json!({"query": "where is the aardvark", "sources": ["memory"]});
    assert_eq!(
        search(&mut session, &client, &settings, &input).await,
        "Found 1 result for \"where is the aardvark\":\n\n\
         [1] [memory] score=0.80 id=1 category=ARCHITECTURE match=fts\n\
         The parser handles quoted text in the parser module."
    );
    assert!(client.calls().is_empty());
}

#[tokio::test]
async fn ids_preserve_answer_bytes_even_when_no_id_resolves() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = search_session(dir.path());
    let client = Modules::serving("notices-ids", 'a');
    let fake = embeddings::Fake::serving(Vec::new());
    let settings = Settings {
        embedding: Some(embeddings::linked(&Link::over(Arc::clone(&fake)))),
        ..settings(json!({"provider": "off"}))
    };
    let found = search(&mut session, &client, &settings, &json!({"query": "#1"})).await;
    assert_eq!(
        found,
        "Found 1 result for \"#1\":\n\n\
         [1] [memory] score=1.00 id=1 category=ARCHITECTURE match=fts\n\
         The parser handles quoted text in the parser module."
    );
    assert!(fake.params("models.list").is_empty());
    let missing = search(&mut session, &client, &settings, &json!({"query": "#99"})).await;
    assert_eq!(
        missing,
        "No hidden results found for \"#99\".\n\n\
         Git commits: no git repository — commit search unavailable for this project."
    );
    assert_eq!(fake.params("models.list").len(), 1);
}

#[tokio::test]
async fn notes_only_preserve_answer_bytes_without_embedding() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = search_session(dir.path());
    let client = Modules::serving("notices-notes-only", 'a');
    let fake = embeddings::Fake::serving(Vec::new());
    let settings = Settings {
        embedding: Some(embeddings::linked(&Link::over(Arc::clone(&fake)))),
        ..settings(json!({"provider": "off"}))
    };
    let input = json!({"query": "where is the aardvark", "sources": ["note"]});
    assert_eq!(
        search(&mut session, &client, &settings, &input).await,
        no_results("where is the aardvark")
    );
    assert!(fake.params("models.list").is_empty());
}

#[tokio::test]
async fn projectless_raw_message_search_preserves_answer_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = setup_search_session(dir.path(), &[], false);
    let client = Modules::serving("notices-messages-only", 'a');
    let fake = embeddings::Fake::serving(Vec::new());
    let settings = Settings {
        embedding: Some(embeddings::linked(&Link::over(Arc::clone(&fake)))),
        ..settings(json!({"provider": "off"}))
    };
    let input = json!({"query": "where is the aardvark", "sources": ["message"]});
    assert_eq!(
        search(&mut session, &client, &settings, &input).await,
        no_results("where is the aardvark")
    );
    assert_eq!(fake.params("models.list").len(), 1);
}

#[tokio::test]
async fn non_prose_preserves_answer_bytes_without_reranking() {
    let module = "notices-non-prose";
    let dir = tempfile::tempdir().unwrap();
    let mut session = search_session(dir.path());
    let client = Modules::with_lanes(module, Vec::new());
    let settings = Settings {
        rerank: Reranker::Synapse(module.into()),
        ..settings(json!({"provider": "off"}))
    };
    let input = json!({"query": "Zebra", "sources": ["memory"]});
    assert_eq!(
        search(&mut session, &client, &settings, &input).await,
        "Found 1 result for \"Zebra\":\n\n\
         [1] [memory] score=0.80 id=2 category=ARCHITECTURE match=fts\n\
         Zebra: quotes stay as written."
    );
    assert!(client.calls().is_empty());
}

#[tokio::test]
async fn vector_and_successful_rerank_preserve_answer_bytes() {
    let module = "notices-success";
    let dir = tempfile::tempdir().unwrap();
    let mut session = search_session(dir.path());
    let client = Modules::serving(module, 'a');
    let fake = embeddings::Fake::serving(embeddings::lanes(DEFAULT_MODEL, [true; 4]));
    let provider = embeddings::linked(&Link::over(Arc::clone(&fake)));
    let settings = Settings {
        embedding: Some(provider),
        rerank: Reranker::Synapse(module.into()),
        ..settings(json!({"provider": "off"}))
    };
    assert_eq!(
        search(&mut session, &client, &settings, &query()).await,
        "Found 2 results for \"how does the parser treat quoted text\":\n\n\
         [1] [memory] score=0.40 id=2 category=ARCHITECTURE match=fts\n\
         Zebra: quotes stay as written.\n\n\
         [2] [memory] score=0.80 id=1 category=ARCHITECTURE match=fts\n\
         The parser handles quoted text in the parser module."
    );
    assert_eq!(fake.params("embed.query").len(), 1);
    assert_eq!(
        client.calls(),
        calls_to(module, &["models.list", "rerank.score"])
    );
}

#[tokio::test]
async fn no_embedding_lane_adds_one_line_for_message_search_with_a_project() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = search_session(dir.path());
    let client = Modules::serving("notices-no-embedding-lane", 'a');
    let fake = embeddings::Fake::serving(Vec::new());
    let settings = Settings {
        embedding: Some(embeddings::linked(&Link::over(Arc::clone(&fake)))),
        ..settings(json!({"provider": "off"}))
    };
    let query = "where is the aardvark";
    let input = json!({"query": query, "sources": ["message"]});
    let answer = search(&mut session, &client, &settings, &input).await;
    assert_eq!(answer, format!("{}\n{NO_MEANING}", no_results(query)));
    assert_eq!(fake.params("models.list").len(), 1);
    assert!(fake.params("embed.query").is_empty());
}

#[tokio::test]
async fn an_unbound_engine_adds_one_meaning_unavailable_line() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = search_session(dir.path());
    let client = Modules::serving("notices-unbound-embedding", 'a');
    let settings = settings(json!({"provider": "synapse"}));
    let input = json!({"query": "aardvark", "sources": ["memory"]});
    let answer = search(&mut session, &client, &settings, &input).await;
    assert_eq!(answer, format!("{}\n{NO_MEANING}", no_results("aardvark")));
}

async fn check_embedding_refusal(code: &str, notice: &str) {
    let dir = tempfile::tempdir().unwrap();
    let mut session = search_session(dir.path());
    let client = Modules::serving("notices-embedding-refusal", 'a');
    for method in ["models.list", "embed.query"] {
        let fake = embeddings::Fake::serving(embeddings::lanes(DEFAULT_MODEL, [true; 4]));
        fake.refuse(method, Refusal::new(code));
        let link = Link::over(Arc::clone(&fake));
        let settings = Settings {
            embedding: Some(embeddings::linked(&link)),
            ..settings(json!({"provider": "off"}))
        };
        let input = json!({"query": "aardvark", "sources": ["memory"]});
        let answer = search(&mut session, &client, &settings, &input).await;
        assert_eq!(
            answer,
            format!("{}\n{notice}", no_results("aardvark")),
            "{method}"
        );
        assert_eq!(fake.params(method).len(), 1);
        if method == "models.list" {
            let cached = Settings {
                embedding: Some(embeddings::linked(&link)),
                ..settings
            };
            assert_eq!(search(&mut session, &client, &cached, &input).await, answer);
            assert_eq!(fake.params(method).len(), 1);
        }
    }
}

#[tokio::test]
async fn embedding_timeout_adds_one_timeout_line() {
    check_embedding_refusal("deadline_exceeded", MEANING_TIMEOUT).await;
}

#[tokio::test]
async fn embedding_failure_adds_one_line_without_engine_error_text() {
    check_embedding_refusal("private engine refusal", MEANING_FAILED).await;
}

#[tokio::test]
async fn invalid_remote_embedding_adds_one_setup_line_without_endpoint_details() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = search_session(dir.path());
    let client = Modules::serving("notices-bad-remote-embedding", 'a');
    for remote in [
        json!({"provider": "openai-compatible", "model": "private model"}),
        json!({"provider": "openai-compatible", "endpoint": "https://example.com"}),
        json!({"provider": "openai-compatible", "endpoint": "file:///private", "model": "private model"}),
    ] {
        let settings = settings(remote);
        assert!(settings.embedding.is_none());
        let input = json!({"query": "aardvark", "sources": ["memory"]});
        assert_eq!(
            search(&mut session, &client, &settings, &input).await,
            format!("{}\n{BAD_REMOTE}", no_results("aardvark"))
        );
    }
}

#[tokio::test]
async fn meaning_and_no_rerank_lane_lines_follow_results_and_existing_diagnostics() {
    let module = "notices-no-rerank-lane";
    let dir = tempfile::tempdir().unwrap();
    let mut session = search_session(dir.path());
    let client = Modules::with_lanes(module, Vec::new());
    let mut settings = settings(json!({"provider": "off"}));
    settings.git_commits_enabled = true;
    let mut input = query();
    input["sources"] = json!(["memory", "git_commit"]);
    let ordinary = search(&mut session, &client, &settings, &input).await;
    assert!(ordinary
        .ends_with("Git commits: no git repository — commit search unavailable for this project."));
    settings.embedding = Some(embeddings::linked(&Link::over(embeddings::Fake::serving(
        Vec::new(),
    ))));
    settings.rerank = Reranker::Synapse(module.into());
    let answer = search(&mut session, &client, &settings, &input).await;
    assert_eq!(
        answer,
        format!("{ordinary}\n{NO_MEANING}\nReranking skipped: no_model")
    );
    assert_eq!(client.calls(), calls_to(module, &["models.list"]));
}

async fn check_rerank_refusal(
    code: &'static str,
    notice: &str,
    pin_module: &'static str,
    score_module: &'static str,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut session = search_session(dir.path());
    let mut settings = settings(json!({"provider": "off"}));
    let client = Modules::serving(pin_module, 'a');
    let ordinary = search(&mut session, &client, &settings, &query()).await;
    assert!(!zebra_first(&ordinary), "{ordinary}");
    assert!(client.calls().is_empty());

    *client.list_error.lock().unwrap() = Some(code);
    settings.rerank = Reranker::Synapse(pin_module.into());
    let expected = format!("{ordinary}\nReranking skipped: {notice}");
    assert_eq!(
        search(&mut session, &client, &settings, &query()).await,
        expected
    );
    assert_eq!(client.calls(), calls_to(pin_module, &["models.list"]));

    let client = Modules::serving(score_module, 'a');
    client.score_steps([ScoreStep::Reply(
        0,
        json!({"result": {"error": {"code": code}}}),
    )]);
    settings.rerank = Reranker::Synapse(score_module.into());
    assert_eq!(
        search(&mut session, &client, &settings, &query()).await,
        expected
    );
    assert_eq!(
        client.calls(),
        calls_to(score_module, &["models.list", "rerank.score"])
    );
}

#[tokio::test]
async fn local_reranker_timeout_adds_one_timeout_line() {
    check_rerank_refusal(
        "deadline_exceeded",
        "timeout",
        "notices-pin-timeout",
        "notices-score-timeout",
    )
    .await;
}

#[tokio::test]
async fn local_reranker_failure_adds_one_line_without_engine_error_text() {
    check_rerank_refusal(
        "private engine refusal",
        "engine_error",
        "notices-pin-failed",
        "notices-score-failed",
    )
    .await;
}
