use super::*;
use crate::embedding::synapse::{tests as embeddings, Link, DEFAULT_MODEL};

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
