use super::*;
use crate::search::rerank;

const METAL: &str = "gte-reranker-modernbert-base-metal";

#[tokio::test]
async fn budget_refused_lab_searches_return_words_without_a_paid_rerank() {
    use crate::embedding::circuit_tests::Endpoint;
    use crate::ports_joined_tests::spend::verdicts::{tracker, Answer, REFUSE, REFUSE_OVERALL};
    use crate::spend::Limit;
    let endpoint = Endpoint::hanging().await;
    let reporter = crate::spend::Reporter::default();
    let mut verdicts = tracker(
        &reporter,
        [
            Answer::Reply(REFUSE),
            Answer::Reply(REFUSE_OVERALL),
            Answer::Reply(REFUSE_OVERALL),
        ],
    );
    let (embedding, rerank) =
        crate::ports_joined_tests::spend::configured(&endpoint, &reporter, true).await;
    let fixture = Fixture::new();
    let mut spec = fixture.spec_value();
    spec["tools"] = json!(["history_search", "memory_search"]);
    let mut lab = Lab::load(fixture.start(&spec).await.unwrap(), Some(embedding)).unwrap();
    lab.ranking = ranking::Runtime::new(Arc::new(Client::new(&[], &[])), rerank);
    let lab = Arc::new(lab);
    let query = json!({"query": "how does sharedterm work here"});
    for (tool, token, limit) in [
        ("memory_search", "id=7", Limit::Project),
        ("history_search", "indexed project message", Limit::Overall),
    ] {
        let output = lab.clone().tool(tool, query.clone()).await.unwrap();
        assert!(output.contains(token), "{output}");
        assert_eq!(output.matches(limit.notice()).count(), 1, "{output}");
        assert_eq!(verdicts.try_recv().unwrap()["params"]["kind"], "embedding");
    }
    assert!(
        verdicts.try_recv().is_err(),
        "embedding refusal must skip reranking"
    );
    let mut lab = Arc::try_unwrap(lab).ok().unwrap();
    lab.embedding = None;
    let output = Arc::new(lab).tool("history_search", query).await.unwrap();
    assert!(output.contains("indexed project message"), "{output}");
    assert_eq!(
        output.matches(Limit::Overall.notice()).count(),
        1,
        "{output}"
    );
    assert_eq!(verdicts.try_recv().unwrap()["params"]["kind"], "search");
    assert_eq!(
        endpoint
            .connections
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

#[tokio::test]
async fn lab_history_scores_prose_groups_and_logs_group_local_fallbacks() {
    const QUERY: &str = "How does sharedterm work here?";
    const CUDA: &str = "gte-reranker-modernbert-base-cuda";
    let fixture = Fixture::new();
    let conn = fixture.open_frozen();
    conn.execute(
        "UPDATE compartments SET p1=?1 WHERE id=2",
        [format!("Full second tier {}", "é".repeat(800))],
    )
    .unwrap();
    for (sha, at) in [("old", 1000), ("new", 2000)] {
        conn.execute("INSERT INTO git_commits (sha,project_path,short_sha,message,author,committed_at,indexed_at)
            VALUES (?1,'p',?1,?2,'author',?3,1)", params![sha,QUERY,at]).unwrap();
    }
    drop(conn);
    let mut spec = fixture.spec_value();
    spec["tools"] = json!(["history_search"]);
    let mut lab = Lab::load(fixture.start(&spec).await.unwrap(), None).unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let trace = requests.clone();
    lab.ranking = ranking::Runtime::scripted(
        "lab-rerank-fixture",
        Box::new(move |session, module, method, input, timeout| {
            let trace = trace.clone();
            Box::pin(async move {
                assert_eq!(session.session, "rerank-lab");
                assert_eq!(module, "lab-rerank-fixture");
                let fingerprint = "a".repeat(64);
                if method == "models.list" {
                    // The listing gets what is left of the pin's deadline when
                    // it is sent: the whole limit, less the instants since the
                    // deadline was set.
                    assert!(
                        timeout <= rerank::SYNAPSE_DEADLINE
                            && timeout
                                > rerank::SYNAPSE_DEADLINE - std::time::Duration::from_secs(1),
                        "{timeout:?}"
                    );
                    return Ok(
                        json!({"result":{"table_epoch":7,"models":[{"model_id":CUDA,"default_for_task":"rerank","serving_admission":"enabled","fingerprints":[fingerprint]}]}}),
                    );
                }
                assert_eq!(method, "rerank.score");
                assert_eq!(input["model"], CUDA);
                assert_eq!(input["required_fingerprint"], fingerprint);
                assert_eq!(timeout, std::time::Duration::from_secs(5));
                assert_eq!(input["query"], QUERY);
                let documents = input["candidates"].as_array().unwrap();
                assert_eq!(documents.len(), 2, "{input}");
                assert!(documents
                    .iter()
                    .all(|document| document.as_str().unwrap().len() <= 1024));
                trace.lock().unwrap().push(input.clone());
                if documents[0].as_str().unwrap().starts_with("message ") {
                    return Ok(json!({"error":{"code":"queue_full"}}));
                }
                Ok(json!({"result":{"fingerprint":fingerprint,"table_epoch":7,"scores":[0.1,0.9]}}))
            })
        }),
    );
    lab.ranking
        .bind(&cortexkit_role_compaction::read::SessionRef::new(
            "ra",
            "mock",
            "rerank-lab",
        ));
    let lab = Arc::new(lab);
    let search = |input| lab.clone().tool("history_search", input);
    let reranked = search(json!({"query":QUERY})).await.unwrap();
    assert!(
        group(&reranked, "Summaries")
            .lines()
            .next()
            .unwrap()
            .ends_with("ref=s2:1-4"),
        "{reranked}"
    );
    assert!(
        group(&reranked, "The person's messages")
            .lines()
            .next()
            .unwrap()
            .ends_with("ref=s1:12"),
        "{reranked}"
    );
    assert_eq!(
        search(json!({"query":QUERY,"order":"newest"}))
            .await
            .unwrap_err(),
        ORDER_REMOVED
    );
    search(json!({"query":"sharedterm"})).await.unwrap();
    {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[0]["candidates"][0]
            .as_str()
            .unwrap()
            .starts_with("message "));
        for request in requests.iter() {
            assert_eq!(request["max_queue_ms"], 3000);
            assert_eq!(request["deadline_ms"], 5000);
        }
        let summary = requests
            .iter()
            .find(|r| {
                r["candidates"][0]
                    .as_str()
                    .unwrap()
                    .starts_with("compartment ")
            })
            .unwrap();
        assert!(summary["candidates"][1]
            .as_str()
            .unwrap()
            .contains("Full second tier"));
    }
    assert_eq!(
        lab.ranking.report(true),
        json!({"configured":true,"enabled":true,"calls":3,"failures":1,"pin_failures":0})
    );
    let log = fs::read_to_string(fixture.out.join("history-searches.jsonl")).unwrap();
    let rows: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows[1]["reranked"],
        json!({"summaries":true,"people":false,"commits":true})
    );
    assert_eq!(rows[1]["not_reranked"], json!({"people":"queue_full"}));
    for hit in rows[1]["hits"].as_array().unwrap() {
        if hit["group"] == "people" {
            assert!(hit["score"].is_null() && hit["rank"].is_null());
            assert_eq!(hit["passed"], false);
            assert_eq!(hit["section"], "Most relevant");
        } else {
            assert!(hit["score"].is_number() && hit["rank"].is_number());
            assert_eq!(hit["passed"], true);
        }
    }
    assert_eq!(
        rows[2]["not_reranked"],
        json!({"summaries":"not_prose","people":"not_prose","commits":"not_prose"})
    );

    let mut lab = Arc::into_inner(lab).unwrap();
    lab.spec.rerank = false;
    let lab = Arc::new(lab);
    let disabled = lab
        .clone()
        .tool("history_search", json!({"query":QUERY}))
        .await
        .unwrap();
    assert!(
        group(&disabled, "Summaries")
            .lines()
            .next()
            .unwrap()
            .ends_with("ref=s1:1-4 (shown before, not opened)"),
        "{disabled}"
    );
    assert_eq!(requests.lock().unwrap().len(), 3);
    assert_eq!(lab.ranking.report(false)["enabled"], false);
}

#[tokio::test]
async fn lab_scores_people_then_summaries_before_the_shared_deadline_cuts_commits() {
    use tokio::time::{self, Duration};
    const QUERY: &str = "How does sharedterm work here?";
    let fixture = Fixture::new();
    let conn = fixture.open_frozen();
    conn.execute("INSERT INTO git_commits (sha,project_path,short_sha,message,author,committed_at,indexed_at)
        VALUES ('old','p','old',?1,'author',1000,1)", [QUERY]).unwrap();
    drop(conn);
    let mut spec = fixture.spec_value();
    spec["tools"] = json!(["history_search"]);
    let mut lab = Lab::load(fixture.start(&spec).await.unwrap(), None).unwrap();
    let order = Arc::new(Mutex::new(Vec::new()));
    let trace = order.clone();
    lab.ranking = ranking::Runtime::scripted(
        "lab-rerank-deadline-fixture",
        Box::new(move |_, _, method, input, timeout| {
            let trace = trace.clone();
            Box::pin(async move {
                let fingerprint = "d".repeat(64);
                if method == "models.list" {
                    return Ok(
                        json!({"result":{"table_epoch":7,"models":[{"model_id":METAL,"default_for_task":"rerank","serving_admission":"enabled","fingerprints":[fingerprint]}]}}),
                    );
                }
                let docs = input["candidates"].as_array().unwrap();
                let first = docs[0].as_str().unwrap();
                let group = if first.starts_with("message ") {
                    "people"
                } else if first.starts_with("compartment ") {
                    "summaries"
                } else {
                    "commits"
                };
                trace.lock().unwrap().push((
                    group,
                    input["max_queue_ms"].clone(),
                    input["deadline_ms"].clone(),
                    timeout,
                ));
                time::sleep(Duration::from_secs(4)).await;
                let scores = vec![1.0; docs.len()];
                Ok(json!({"result":{"fingerprint":fingerprint,"table_epoch":7,"scores":scores}}))
            })
        }),
    );
    lab.ranking
        .bind(&cortexkit_role_compaction::read::SessionRef::new(
            "ra",
            "mock",
            "lab-rerank-deadline",
        ));
    time::pause();
    let deadline = time::Instant::now() + Duration::from_secs(10);
    Arc::new(lab)
        .history_search_until(json!({"query":QUERY}), false, deadline)
        .await
        .unwrap();
    let log = fs::read_to_string(fixture.out.join("history-searches.jsonl")).unwrap();
    let row: Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
    assert_eq!(
        row["reranked"],
        json!({"people":true,"summaries":true,"commits":false})
    );
    assert_eq!(row["not_reranked"], json!({"commits":"timeout"}));
    let order = order.lock().unwrap();
    assert_eq!(
        order.iter().map(|call| call.0).collect::<Vec<_>>(),
        ["people", "summaries", "commits"]
    );
    let (_, queue, call, transport) = &order[2];
    assert_eq!(queue, call);
    assert_eq!(call.as_u64(), Some(transport.as_millis() as u64));
    assert!((1900..=2000).contains(&call.as_u64().unwrap()), "{call}");
}

#[tokio::test]
async fn lab_scores_the_budget_cut_without_a_skip_and_caps_the_retry_queue() {
    use std::time::Duration;
    use tokio::time::{self, Instant};

    let fixture = Fixture::new();
    let mut spec = fixture.spec_value();
    spec["tools"] = json!(["history_search"]);
    let mut lab = Lab::load(fixture.start(&spec).await.unwrap(), None).unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let trace = requests.clone();
    lab.ranking = ranking::Runtime::scripted(
        "lab-rerank-inline-budget",
        Box::new(move |_, _, method, input, budget| {
            let trace = trace.clone();
            Box::pin(async move {
                let fingerprint = "a".repeat(64);
                if method == "models.list" {
                    return Ok(
                        json!({"result": {"table_epoch": 1, "models": [{"model_id": METAL, "default_for_task": "rerank", "fingerprints": [fingerprint], "serving_admission": "enabled"}]}}),
                    );
                }
                assert_eq!(method, "rerank.score");
                let count = input["candidates"].as_array().unwrap().len();
                trace.lock().unwrap().push((input, budget));
                match count {
                    2 => {
                        time::advance(Duration::from_millis(3500)).await;
                        Ok(
                            json!({"result": {"error": {"code": "request_too_large", "class": "permanent", "details": {"candidates": 2, "max_candidates": 64, "tokens": 10000, "max_tokens": 8192}}}}),
                        )
                    }
                    1 => Ok(
                        json!({"result": {"table_epoch": 1, "fingerprint": fingerprint, "scores": [1.0]}}),
                    ),
                    _ => {
                        panic!("expected a two-document call and a one-document retry, got {count}")
                    }
                }
            })
        }),
    );
    lab.ranking
        .bind(&cortexkit_role_compaction::read::SessionRef::new(
            "ra",
            "mock",
            "lab-rerank-budget",
        ));
    time::pause();
    let deadline = Instant::now() + Duration::from_secs(10);
    Arc::new(lab)
        .history_search_until(
            json!({"query": "How does sharedterm work here?"}),
            true,
            deadline,
        )
        .await
        .unwrap();
    let requests = requests.lock().unwrap();
    let [(first, first_budget), (retry, retry_budget)] = requests.as_slice() else {
        panic!("{requests:?}")
    };
    assert_eq!(
        (*first_budget, *retry_budget),
        (Duration::from_secs(5), Duration::from_millis(1500))
    );
    assert_eq!(first["max_queue_ms"], 3000);
    assert_eq!(first["deadline_ms"], 5000);
    let mut expected = first.clone();
    expected["candidates"].as_array_mut().unwrap().truncate(1);
    expected["deadline_ms"] = json!(1500);
    expected["max_queue_ms"] = json!(1500);
    assert_eq!(retry, &expected);

    let log = fs::read_to_string(fixture.out.join("history-searches.jsonl")).unwrap();
    let row: Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
    assert_eq!(row["reranked"], json!({"summaries": true}));
    assert_eq!(row["not_reranked"], json!({}));
    let hits = row["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["score"], 1.0);
    assert!(hits[1]["score"].is_null());
}

#[tokio::test]
async fn confirmation_evidence_uses_the_same_prose_reranker_and_log() {
    const QUERY: &str = "Why did we change sharedterm in the project?";
    let fixture = Fixture::new();
    let conn = fixture.open_frozen();
    conn.execute("UPDATE memories SET content=?1 WHERE id=7", [QUERY])
        .unwrap();
    drop(conn);
    let mut spec = fixture.spec_value();
    spec["confirm_record_removals"] = json!(true);
    let mut lab = Lab::load(fixture.start(&spec).await.unwrap(), None).unwrap();
    lab.ranking = ranking::Runtime::scripted(
        "lab-confirm-rerank-fixture",
        Box::new(|_, _, method, input, _| {
            Box::pin(async move {
                let fingerprint = "b".repeat(64);
                if method == "models.list" {
                    return Ok(
                        json!({"result":{"table_epoch":7,"models":[{"model_id":METAL,"default_for_task":"rerank","serving_admission":"enabled","fingerprints":[fingerprint]}]}}),
                    );
                }
                assert_eq!(method, "rerank.score");
                assert_eq!(input["query"], QUERY);
                assert_eq!(input["candidates"].as_array().unwrap().len(), 2);
                Ok(json!({"result":{"fingerprint":fingerprint,"table_epoch":7,"scores":[1.0,2.0]}}))
            })
        }),
    );
    lab.ranking
        .bind(&cortexkit_role_compaction::read::SessionRef::new(
            "ra",
            "mock",
            "confirm-rerank-lab",
        ));
    let lab = Arc::new(lab);
    let entry = json!({"id":7,"verdict":"retire","confidence":80,"life":"long","proof":"record","evidence":[],"note":"No longer applies","reasoning":"I checked the recorded replacement."});
    let result = lab
        .clone()
        .tool("submit", json!({"verdicts":[entry]}))
        .await
        .unwrap();
    assert!(result.contains("confirmation evidence"));
    assert!(
        group(&result, "Summaries")
            .lines()
            .next()
            .unwrap()
            .ends_with("ref=s2:1-4"),
        "{result}"
    );
    assert_eq!(lab.ranking.report(true)["calls"], 1);
    let log = fs::read_to_string(fixture.out.join("history-searches.jsonl")).unwrap();
    let search: Value = serde_json::from_str(log.lines().nth(1).unwrap()).unwrap();
    assert_eq!(search["query"], QUERY);
    assert_eq!(search["reranked"], json!({"summaries":true}));
}
