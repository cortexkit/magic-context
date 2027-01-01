use super::*;
use crate::embedding::synapse::Link;
use crate::embedding::Provider;
use crate::ports_joined_tests::synapse::Fake;

const BOTH: &str =
    include_str!("../../../testdata/synapse-models-list-default-v1/both-tasks-marked.json");
const ONE_PAIR: &str =
    include_str!("../../../testdata/synapse-models-list-default-v1/one-pair-installed.json");
const NOTHING: &str =
    include_str!("../../../testdata/synapse-models-list-default-v1/nothing-installed.json");

fn provider(client: &Arc<Fake>) -> Provider {
    Provider::from_tiers(&json!({}), &json!({}), std::path::Path::new(""))
        .unwrap()
        .with_synapse_link(&Link::over(Arc::clone(client)))
}

#[tokio::test]
async fn the_engine_samples_decode_for_both_tasks() {
    for (sample, expected_embed, expected_rerank) in [
        (BOTH, Some("qwen3-embedding-0.6b-metal"), Some(METAL)),
        (ONE_PAIR, Some("gte-modernbert-base-metal"), Some(METAL)),
        (NOTHING, None, None),
    ] {
        let response = sample_response(sample);
        let actual = pin(response.clone()).unwrap();
        assert_eq!(actual.as_ref().map(|p| p.lane_for_test()), expected_rerank);
        if let Some(pinned) = actual {
            assert_eq!(pinned.table_epoch, 2);
            assert_eq!(
                pinned.fingerprint,
                "f6c27197647b9d6302971dcda763d23391d5c7e7d45e78606e826bdf0bac4c4d"
            );
        }
        let rows = response["result"]["models"].as_array().unwrap().clone();
        let embedding_client = Fake::serving(rows);
        let (result, _) = provider(&embedding_client)
            .search_query_outcome("query")
            .await;
        let sent = embedding_client.params("embed.query");
        if let Some(expected) = expected_embed {
            assert!(result.is_ok());
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0]["model"], expected);
            assert_eq!(sent[0]["required_epoch"], 2);
        } else {
            assert_eq!(result, Err(crate::embedding::SearchFailure::Unavailable));
            assert!(sent.is_empty());
        }
    }
}

/// Search ranks prose, so a model for text goes before the engine's default,
/// but only one that is served. Otherwise the default ranks as before.
#[test]
fn a_served_ranking_model_for_text_goes_before_the_default() {
    const TEXT: &str = "mmbert-reranker-base-metal";
    let with = |change: &dyn Fn(&mut Value, &mut Value)| {
        let mut reply = sample_response(BOTH);
        let rows = reply["result"]["models"].as_array_mut().unwrap();
        let default = rows
            .iter()
            .position(|row| row["default_for_task"] == "rerank")
            .unwrap();
        rows[default]["task"] = json!("rerank");
        rows[default]["suited_for"] = json!(["code"]);
        let mut text = rows[default].clone();
        text["model_id"] = json!(TEXT);
        text["fingerprints"] = json!(["c".repeat(64)]);
        text["suited_for"] = json!(["text"]);
        text["default_for_task"] = Value::Null;
        change(&mut text, &mut rows[default]);
        rows.insert(0, text);
        pin(reply).unwrap().unwrap().lane_for_test().to_owned()
    };
    assert_eq!(with(&|_, _| ()), TEXT);
    for refused in [
        &|text: &mut Value, _: &mut Value| text["serving_admission"] = json!("disabled"),
        &|text: &mut Value, _: &mut Value| text["suited_for"] = json!(["code"]),
        &|text: &mut Value, _: &mut Value| text["suited_for"] = Value::Null,
        &|text: &mut Value, _: &mut Value| text["task"] = json!("embed"),
        // Two models for text: the engine's own choice decides.
        &|_: &mut Value, default: &mut Value| default["suited_for"] = json!(["code", "text"]),
    ] as [&dyn Fn(&mut Value, &mut Value); 5]
    {
        assert_eq!(with(refused), METAL);
    }
}

#[tokio::test]
async fn old_named_lanes_are_not_a_fallback_for_a_task_without_a_mark() {
    for (module, embed, rerank) in [
        ("rerank-defaults-none", false, false),
        ("rerank-defaults-embed-only", true, false),
        ("rerank-defaults-rerank-only", false, true),
        ("rerank-defaults-both", true, true),
    ] {
        let mut rows = sample_response(BOTH)["result"]["models"]
            .as_array()
            .unwrap()
            .clone();
        for row in &mut rows {
            let keep = match row["default_for_task"].as_str().unwrap() {
                "embed" => embed,
                "rerank" => rerank,
                task => panic!("unexpected task {task}"),
            };
            if !keep {
                row.as_object_mut().unwrap().remove("default_for_task");
            }
        }
        let client = Modules::with_lanes(module, rows.clone());
        let embedding_client = Fake::serving(rows);
        let settings = Settings {
            embedding: Some(provider(&embedding_client)),
            // This hosted model setting must not steer the local backend.
            rerank: Reranker::from_tiers(
                &json!({"rerank": {"module": module, "model": "old-hosted-model"}}),
                &json!({}),
            ),
            ..Settings::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let mut session = search_session(dir.path());
        let output = crate::test_log::capture();
        let answer = session
            .tool(&client, &settings, "ctx_search", &query())
            .await
            .unwrap();
        assert_eq!(
            answer.contains(
                "Matched by words only: meaning search is not available on this computer."
            ),
            !embed,
            "{answer}"
        );
        assert_eq!(
            answer.contains("Reranking skipped: no_model"),
            !rerank,
            "{answer}"
        );
        assert_eq!(zebra_first(&answer), rerank, "{answer}");
        assert_eq!(
            embedding_client.params("embed.query").len(),
            usize::from(embed)
        );
        assert_eq!(client.requests().len(), usize::from(rerank));
        assert_eq!(
            output.count(&format!(
                "the Synapse module does not mark default models module={module}"
            )),
            usize::from(!embed && !rerank)
        );
    }
}

#[tokio::test]
async fn search_and_upkeep_keep_vectors_separate_by_fingerprint() {
    let rows = sample_response(BOTH)["result"]["models"]
        .as_array()
        .unwrap()
        .clone();
    let old = provider(&Fake::serving(rows.clone()));
    let mut changed = rows;
    changed
        .iter_mut()
        .find(|row| row["default_for_task"] == "embed")
        .unwrap()["fingerprints"] = json!(["b".repeat(64)]);
    let current = provider(&Fake::serving(changed));
    assert!(old.prepare().await);
    assert!(current.prepare().await);
    let (old_id, current_id) = (old.model_id(), current.model_id());
    assert_ne!(old_id, current_id, "the lane name stayed the same");

    let dir = tempfile::tempdir().unwrap();
    let mut session = search_session_with_memories(dir.path(), &["Indigo satin", "Scarlet linen"]);
    let db = ContextDb::open(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        // Both vectors have the query's width and would match if searched.
        for (memory_id, model_id) in [(1, &old_id), (2, &current_id)] {
            conn.execute(
                "INSERT INTO memory_embeddings VALUES(?1, ?2, ?3)",
                params![memory_id, crate::embedding::encode(&[100.0, 1.0]), model_id],
            )
            .unwrap();
        }
    });
    let client = Modules::with_lanes("rerank-off-fingerprint-test", Vec::new());
    for (embedding, want, other) in [
        (old, "Indigo satin", "Scarlet linen"),
        (current.clone(), "Scarlet linen", "Indigo satin"),
    ] {
        let settings = Settings {
            embedding: Some(embedding),
            rerank: Reranker::Off,
            ..Settings::default()
        };
        let answer = session
            .tool(
                &client,
                &settings,
                "ctx_search",
                &json!({"query": "aardvark", "sources": ["memory"]}),
            )
            .await
            .unwrap();
        assert!(answer.contains(want) && !answer.contains(other), "{answer}");
    }
    let plan = crate::upkeep::Plan {
        memory: true,
        embedding: Some(current),
        git: None,
    };
    let report =
        crate::upkeep::run_project(&db, "test-project", dir.path(), &plan, &|| 1_000).await;
    assert_eq!(report.memories_embedded, 1);
    db.with_connection(|conn| {
        let ids = |model: &str| {
            conn.prepare(
                "SELECT memory_id FROM memory_embeddings WHERE model_id = ?1 ORDER BY memory_id",
            )
            .unwrap()
            .query_map([model], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
        };
        assert_eq!(ids(&old_id), [1]);
        assert_eq!(ids(&current_id), [1, 2]);
    });
}

#[tokio::test]
async fn both_marked_models_keep_the_base_requests_and_store_key() {
    let response: Value = serde_json::from_str::<Value>(BOTH).unwrap()["response"].clone();
    let rows = response["result"]["models"].as_array().unwrap().clone();
    // The test module ID isolates the process-wide reranker pin from other tests.
    let module = "rerank-default-fixture-wire";
    let mut client = Modules::with_lanes(module, rows.clone());
    client.list_reply = Some(response);
    let embedding_client = Fake::serving(rows);
    let provider = provider(&embedding_client);
    let settings = Settings {
        embedding: Some(provider.unbound()),
        rerank: Reranker::Synapse(module.into()),
        ..Settings::default()
    };

    let dir = tempfile::tempdir().unwrap();
    let mut session = search_session(dir.path());
    let answer = session
        .tool(&client, &settings, "ctx_search", &query())
        .await
        .unwrap();
    assert!(zebra_first(&answer), "{answer}");
    assert!(!answer.contains("Matched by words only"), "{answer}");
    let db = ContextDb::open(&dir.path().join("context.db")).unwrap();
    let plan = crate::upkeep::Plan {
        memory: true,
        embedding: Some(provider),
        git: None,
    };
    let report =
        crate::upkeep::run_project(&db, "test-project", dir.path(), &plan, &|| 1_000).await;
    assert_eq!(report.memories_embedded, 2);
    let keys: Vec<String> = db.with_connection(|conn| {
        conn.prepare("SELECT model_id FROM memory_embeddings ORDER BY memory_id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    });
    assert_eq!(
        keys,
        ["synapse:v1:26911d52c887477b04731c80b48420d8d7d3b136f033841eba6611b3fd174779"; 2]
    );
    assert_eq!(
        client.calls(),
        calls_to(module, &["models.list", "rerank.score"])
    );
    let recording = json!({
        "embed_models.list": embedding_client.params("models.list"),
        "embed.query": embedding_client.params("embed.query"),
        "embed.batch": embedding_client.params("embed.batch"),
        "rerank_models.list": [{}],
        "rerank.score": client.requests(),
        "stored_model_ids": keys,
    });
    // Recorded from the same search and upkeep batch before ck-mc read the marks.
    let base: Value = serde_json::from_str(include_str!(
        "../../../testdata/synapse-default-models-base-requests.json"
    ))
    .unwrap();
    for (field, expected) in base.as_object().unwrap() {
        assert_eq!(&recording[field], expected, "base recording: {field}");
    }
    assert_eq!(recording, base);
}
