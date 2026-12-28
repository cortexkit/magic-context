use super::*;
use crate::embedding::circuit_tests::{without_auto_advance, Endpoint};
use std::sync::atomic::Ordering;
use std::time::Duration;

const PROJECT_NOTICE: &str =
    "Matched by words only: meaning search was skipped because of the project's spending limit.";

#[tokio::test]
async fn a_spending_limit_returns_only_full_text_with_one_notice_that_names_the_limit() {
    use crate::ports_joined_tests::spend::verdicts::{
        tracker_that, Answer, REFUSE, REFUSE_CREDENTIAL, REFUSE_OVERALL,
    };
    for (answer, notice) in [
        (Answer::Reply(REFUSE), PROJECT_NOTICE),
        (
            Answer::Reply(REFUSE_OVERALL),
            "Matched by words only: meaning search was skipped because of the spending limit for all projects.",
        ),
        (
            Answer::Reply(REFUSE_CREDENTIAL),
            "Matched by words only: meaning search was skipped because of a spending limit.",
        ),
        (
            Answer::Down,
            "Matched by words only: meaning search was skipped because the spending limits can't be checked at the moment.",
        ),
    ] {
        let endpoint = Endpoint::hanging().await;
        let reporter = crate::spend::Reporter::default();
        let installed = Some(cortexkit_role_budget::CatalogAnswer::LimitsKnown);
        let mut verdicts = tracker_that(&reporter, installed, [answer]);
        let (embedding, rerank) = crate::ports_joined_tests::spend::configured(&endpoint, &reporter, true).await;
        let (mut session, client, _, _, mut settings) = fixture();
        let _dir = budget_search_store(&mut session, &embedding);
        settings.embedding = Some(embedding);
        settings.rerank = rerank;
        let input =
            serde_json::json!({"query": "how does the zebra parser work", "sources": ["memory"]});
        let output = session
            .tool(&client, &settings, "ctx_search", &input)
            .await
            .unwrap();
        assert_budget_word_answer(&output, notice);
        assert_eq!(verdicts.try_recv().unwrap()["method"], "budget.verdict");
        assert_eq!(endpoint.connections.load(Ordering::SeqCst), 0);
        assert!(
            verdicts.try_recv().is_err(),
            "no paid rerank after a refused embedding"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_tracker_that_never_answers_costs_a_search_300_ms_and_not_its_meaning() {
    use crate::ports_joined_tests::spend::verdicts::{tracker, Answer};
    let endpoint = Endpoint::hanging().await;
    let reporter = crate::spend::Reporter::default();
    let mut verdicts = tracker(&reporter, [Answer::Hang]);
    let (embedding, _) =
        crate::ports_joined_tests::spend::configured(&endpoint, &reporter, true).await;
    let (mut session, client, _, _, mut settings) = fixture();
    let _dir = budget_search_store(&mut session, &embedding);
    settings.embedding = Some(embedding);
    settings.rerank = crate::search::rerank::Reranker::Off;
    endpoint.respond(200, r#"{"data":[{"embedding":[1,0]}]}"#, false);
    let input = serde_json::json!({"query": "zebra parser", "sources": ["memory"]});
    let output = without_auto_advance("search with a tracker that never answers", async {
        let search = session.tool(&client, &settings, "ctx_search", &input);
        tokio::pin!(search);
        tokio::select! {
            result = verdicts.recv() => assert_eq!(result.unwrap()["method"], "budget.verdict"),
            _ = &mut search => panic!("the search never asked for a verdict"),
        }
        tokio::time::advance(Duration::from_millis(299)).await;
        assert!(futures_util::poll!(&mut search).is_pending());
        assert_eq!(endpoint.connections.load(Ordering::SeqCst), 0);
        tokio::time::advance(Duration::from_millis(1)).await;
        search.await.unwrap()
    })
    .await;
    assert!(output.contains("zebra parser survives keyword fallback"));
    assert!(output.contains("cadmium velvet container"), "{output}");
    assert!(!output.contains("Matched by words only"), "{output}");
    assert_eq!(endpoint.connections.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn budget_refused_rerank_discards_an_already_embedded_search() {
    use crate::ports_joined_tests::spend::verdicts::{tracker, Answer, ALLOW, REFUSE};
    let endpoint = Endpoint::hanging().await;
    let reporter = crate::spend::Reporter::default();
    let mut verdicts = tracker(&reporter, [Answer::Reply(ALLOW), Answer::Reply(REFUSE)]);
    let (embedding, rerank) =
        crate::ports_joined_tests::spend::configured(&endpoint, &reporter, true).await;
    let (mut session, client, _, _, mut settings) = fixture();
    let _dir = budget_search_store(&mut session, &embedding);
    settings.embedding = Some(embedding);
    settings.rerank = rerank;
    endpoint.respond(200, r#"{"data":[{"embedding":[1,0]}]}"#, false);
    let input =
        serde_json::json!({"query": "how does the zebra parser work", "sources": ["memory"]});
    let output = session
        .tool(&client, &settings, "ctx_search", &input)
        .await
        .unwrap();
    assert_budget_word_answer(&output, PROJECT_NOTICE);
    assert_eq!(verdicts.try_recv().unwrap()["params"]["kind"], "embedding");
    assert_eq!(verdicts.try_recv().unwrap()["params"]["kind"], "embedding");
    assert_eq!(endpoint.connections.load(Ordering::SeqCst), 1);
}

fn assert_budget_word_answer(output: &str, notice: &str) {
    assert!(
        output.contains("zebra parser survives keyword fallback"),
        "{output}"
    );
    assert!(!output.contains("cadmium velvet container"), "{output}");
    assert_eq!(output.matches(notice).count(), 1, "{output}");
}

fn budget_search_store(
    session: &mut Session,
    provider: &crate::embedding::Provider,
) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    ContextDb::create_for_tests(&path).unwrap();
    let db = ContextDb::open(&path).unwrap();
    db.with_connection(|conn| {
        conn.execute_batch(
            "INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,first_seen_at,created_at,updated_at,last_seen_at) VALUES
             (1,'project','test-project','swe:architecture','ARCHITECTURE','zebra parser survives keyword fallback','h1',1,1,1,1),
             (2,'project','test-project','swe:architecture','ARCHITECTURE','cadmium velvet container','h2',1,1,1,1)",
        ).unwrap();
        conn.execute("INSERT INTO memory_embeddings VALUES(2,?1,?2)", rusqlite::params![crate::embedding::encode(&[1.0,0.0]), provider.model_id()]).unwrap();
    });
    session.db = Some(Arc::new(db));
    session.project = Some(Project {
        id: "test-project".into(),
        root: dir.path().to_string_lossy().into_owned(),
    });
    dir
}

#[tokio::test(start_paused = true)]
async fn ctx_search_returns_keyword_results_within_the_query_embedding_budget() {
    let mut server = Endpoint::hanging().await;
    // The embedding circuit breaker keeps failure state by URL after the
    // listener closes. Use a distinct path even if the kernel reuses the port.
    let url = format!("{}/query-embedding-budget", server.url);
    let provider = crate::embedding::Provider::for_test(&url, "test-model");
    let (mut session, client, _, _, mut settings) = fixture();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    ContextDb::create_for_tests(&path).unwrap();
    let db = ContextDb::open(&path).unwrap();
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO memories(id,level, owner_id,category, origin_category,content,normalized_hash,first_seen_at,created_at,updated_at,last_seen_at)
             VALUES(1,'project', 'test-project','swe:architecture', 'ARCHITECTURE','zebra parser survives keyword fallback','h',1,1,1,1)",
            [],
        ).unwrap();
    });
    session.db = Some(Arc::new(db));
    session.project = Some(Project {
        id: "test-project".into(),
        root: dir.path().to_string_lossy().into_owned(),
    });
    settings.embedding = Some(provider.clone());
    settings.rerank = crate::search::rerank::Reranker::Off;
    let input = serde_json::json!({"query": "zebra parser", "sources": ["memory"]});
    let output = without_auto_advance("keyword search after its embedding budget", async {
        let search = session.tool(&client, &settings, "ctx_search", &input);
        tokio::pin!(search);
        tokio::select! {
            () = server.read_request() => {},
            _ = &mut search => panic!("the first search must try to embed its query"),
        }
        // Expire the five-second query budget, not the thirty-second
        // upkeep budget. The search must await the real SQLite read next.
        tokio::time::advance(Duration::from_millis(5_001)).await;
        search.await.unwrap()
    })
    .await;
    assert!(
        output.contains("zebra parser survives keyword fallback"),
        "{output}"
    );
    assert!(!output.contains("match=semantic"), "{output}");
    assert_eq!(server.connections.load(Ordering::SeqCst), 1);

    // The search budget expiry is one endpoint failure, shared with upkeep.
    let short =
        provider.with_timeouts_for_test(Duration::from_millis(100), Duration::from_millis(100));
    without_auto_advance("two upkeep embedding deadlines", async {
        for _ in 0..2 {
            let inputs = ["upkeep".into()];
            let upkeep = short.embed_documents(&inputs);
            tokio::pin!(upkeep);
            tokio::select! {
                () = server.read_request() => {},
                _ = &mut upkeep => panic!("upkeep must still try before three failures"),
            }
            tokio::time::advance(Duration::from_millis(101)).await;
            assert!(upkeep.await.is_none());
        }
    })
    .await;
    // Keep the circuit clock fixed while SQLite answers. A fourth HTTP
    // attempt would reach the endpoint instead of returning the keywords.
    let output = without_auto_advance("keyword search with the circuit open", async {
        tokio::select! {
            result = session.tool(&client, &settings, "ctx_search", &input) => result.unwrap(),
            () = server.read_request() => panic!("search sent a request after three endpoint failures"),
        }
    })
    .await;
    assert!(
        output.contains("zebra parser survives keyword fallback"),
        "{output}"
    );
    assert_eq!(server.connections.load(Ordering::SeqCst), 3);
}
