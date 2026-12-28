use super::rerank::{calls_to, lane, marked, search_session_with_memories, Modules, ScoreStep};
use crate::search::rerank::*;
use crate::{pass::Settings, session::Session};
use serde_json::{json, Value};

const METAL: &str = "gte-reranker-modernbert-base-metal";
const MEMORIES: &[&str] = &[
    "Alpha: parser treat quoted text",
    "Bravo: parser treat quoted text",
    "Gamma: parser treat quoted text",
    "Delta: parser treat quoted text",
];

fn token_details() -> Value {
    json!({"candidates": 4, "max_candidates": 64, "tokens": 10000, "max_tokens": 8192})
}

fn refused(code: &str, details: Value) -> Value {
    json!({"result": {"error": {"code": code, "class": "permanent", "details": details}}})
}

fn oversized(ms: u64) -> ScoreStep {
    ScoreStep::Reply(ms, refused("request_too_large", token_details()))
}

fn scored(scores: &[f64]) -> ScoreStep {
    ScoreStep::Reply(
        0,
        json!({"result": {"fingerprint": "a".repeat(64), "table_epoch": 1, "scores": scores}}),
    )
}

async fn search(session: &mut Session, client: &Modules, rerank: Reranker) -> String {
    session
        .tool(
            client,
            &Settings { rerank, ..Settings::default() },
            "ctx_search",
            &json!({"query": "how does the parser treat quoted text", "sources": ["memory"], "limit": 3}),
        )
        .await
        .unwrap()
}

fn assert_prefix_rank(answer: &str, first_request: &Value) {
    let candidates: Vec<_> = first_request["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|doc| doc.as_str().unwrap().lines().nth(1).unwrap())
        .collect();
    let [a, b, c, d] = candidates.as_slice() else {
        panic!("{candidates:?}")
    };
    let at = |title| {
        answer
            .find(title)
            .unwrap_or_else(|| panic!("missing {title}: {answer}"))
    };
    assert!(at(b) < at(a) && at(a) < at(c), "{answer}");
    assert!(!answer.contains(d), "{answer}");
}

fn assert_retry(requests: &[Value], kept: usize, left: u64) {
    let [first, retry] = requests else {
        panic!("{requests:?}")
    };
    assert_eq!(first["deadline_ms"], 1500);
    assert_eq!(first["max_queue_ms"], 100);
    let mut expected = first.clone();
    expected["candidates"]
        .as_array_mut()
        .unwrap()
        .truncate(kept);
    expected["deadline_ms"] = json!(left);
    assert_eq!(retry, &expected);
}

#[tokio::test(start_paused = true)]
async fn token_refusal_scores_the_prefix_in_the_time_left_and_logs_until_full_success() {
    let module = "rerank-inline-token-cut";
    let client = Modules::serving(module, 'a');
    let dir = tempfile::tempdir().unwrap();
    let mut session = search_session_with_memories(dir.path(), MEMORIES);
    let output = crate::test_log::capture();
    for (index, cut) in [true, true, false, true].into_iter().enumerate() {
        let before = client.requests().len();
        if cut {
            client.score_steps([oversized(375), scored(&[0.0, 1.0])]);
        }
        let answer = search(&mut session, &client, Reranker::Synapse(module.into())).await;
        let requests = client.requests();
        if cut {
            assert_retry(&requests[before..], 2, 1125);
            assert_prefix_rank(&answer, &requests[before]);
        } else {
            assert_eq!(requests.len(), before + 1);
            assert_eq!(requests[before], requests[0]);
        }
        let text = output.text();
        let lines: Vec<_> = text.lines().filter(|line| line.contains(module)).collect();
        assert_eq!(lines.len(), if index == 3 { 2 } else { 1 }, "{text}");
        for line in lines {
            for field in [
                "cut its candidate list",
                "kept=2",
                "total=4",
                "tokens=10000",
                "max_tokens=8192",
            ] {
                assert!(line.contains(field), "{line}");
            }
            assert!(
                !line.contains("parser") && !line.contains("Alpha"),
                "{line}"
            );
        }
    }
    let mut expected = vec!["models.list"];
    expected.extend(["rerank.score"; 7]);
    assert_eq!(client.calls(), calls_to(module, &expected));
}

#[tokio::test(start_paused = true)]
async fn successful_cut_ends_generic_fallback_without_rearming_the_cut_notice() {
    let module = "rerank-inline-mixed-recovery";
    let client = Modules::serving(module, 'a');
    let dir = tempfile::tempdir().unwrap();
    let mut session = search_session_with_memories(dir.path(), MEMORIES);
    // A previous cut already announced the size limit. An unrelated error
    // and a later successful cut must not announce that limit again.
    client.score_steps([oversized(0), scored(&[0.0, 1.0])]);
    search(&mut session, &client, Reranker::Synapse(module.into())).await;

    let output = crate::test_log::capture();
    client.score_steps([
        ScoreStep::Reply(0, refused("queue_full", json!({}))),
        oversized(0),
        scored(&[0.0, 1.0]),
        ScoreStep::Reply(0, refused("model_loading", json!({}))),
    ]);
    for _ in 0..3 {
        search(&mut session, &client, Reranker::Synapse(module.into())).await;
    }
    let text = output.text();
    let lines: Vec<_> = text.lines().filter(|line| line.contains(module)).collect();
    assert_eq!(lines.len(), 3, "{text}");
    assert!(
        lines[0].contains("keeping the original ranking") && lines[0].contains("reason=queue_full"),
        "{text}"
    );
    assert!(lines[1].contains("Synapse module scores again"), "{text}");
    assert!(
        lines[2].contains("keeping the original ranking")
            && lines[2].contains("reason=model_loading"),
        "{text}"
    );
}

#[tokio::test(start_paused = true)]
async fn count_refusal_without_tokens_retries_at_the_reported_count() {
    let module = "rerank-inline-count-refusal";
    let client = Modules::serving(module, 'a');
    let dir = tempfile::tempdir().unwrap();
    let mut session = search_session_with_memories(dir.path(), MEMORIES);
    client.score_steps([
        ScoreStep::Reply(
            0,
            refused(
                "request_too_large",
                json!({"candidates": 4, "max_candidates": 2, "max_tokens": 8192}),
            ),
        ),
        scored(&[0.0, 1.0]),
    ]);
    let answer = search(&mut session, &client, Reranker::Synapse(module.into())).await;
    let requests = client.requests();
    assert_retry(&requests, 2, 1500);
    assert_prefix_rank(&answer, &requests[0]);
}

#[tokio::test(start_paused = true)]
async fn published_item_limit_is_applied_before_first_score_but_token_limit_is_not() {
    let module = "rerank-inline-published-count";
    let mut row = marked(lane(METAL, "enabled", 'a'));
    row["inline_budget"] = json!({"max_items": 2, "max_tokens": 1});
    let client = Modules::with_lanes(module, vec![row]);
    let dir = tempfile::tempdir().unwrap();
    let mut session = search_session_with_memories(dir.path(), MEMORIES);
    let baseline = Modules::serving("rerank-inline-no-published-count", 'a');
    search(
        &mut session,
        &baseline,
        Reranker::Synapse("rerank-inline-no-published-count".into()),
    )
    .await;
    let original = baseline.requests().pop().unwrap();
    client.score_steps([scored(&[0.0, 1.0])]);
    let output = crate::test_log::capture();
    let answer = search(&mut session, &client, Reranker::Synapse(module.into())).await;
    let mut expected = original.clone();
    expected["candidates"].as_array_mut().unwrap().truncate(2);
    assert_eq!(client.requests(), [expected]);
    assert_eq!(
        client.calls(),
        calls_to(module, &["models.list", "rerank.score"])
    );
    assert_prefix_rank(&answer, &original);
    let log = output.text();
    assert!(
        log.lines()
            .any(|line| line.contains(module) && line.contains("max_tokens=1")),
        "{log}"
    );
}

#[tokio::test(start_paused = true)]
async fn refused_retry_keeps_the_pin_but_timeout_and_wrong_count_forget_it() {
    for (module, end, reason, relist) in [
        (
            "rerank-inline-double-refusal",
            oversized(0),
            "request_too_large",
            false,
        ),
        (
            "rerank-inline-retry-timeout",
            ScoreStep::Late(
                2500,
                json!({"result": {"fingerprint": "a".repeat(64), "table_epoch": 1, "scores": [0.0, 1.0]}}),
            ),
            "deadline_exceeded",
            true,
        ),
        (
            "rerank-inline-retry-wrong-count",
            scored(&[1.0]),
            "validation",
            true,
        ),
    ] {
        let client = Modules::serving(module, 'a');
        let dir = tempfile::tempdir().unwrap();
        let mut session = search_session_with_memories(dir.path(), MEMORIES);
        let ordinary = search(&mut session, &client, Reranker::Off).await;
        client.score_steps([oversized(500), end]);
        let output = crate::test_log::capture();
        let answer = search(&mut session, &client, Reranker::Synapse(module.into())).await;
        let line = if reason == "deadline_exceeded" {
            "Reranking skipped: timeout"
        } else {
            "Reranking skipped: engine_error"
        };
        assert_eq!(answer, format!("{ordinary}\n{line}"));
        assert_eq!(
            client.calls(),
            calls_to(module, &["models.list", "rerank.score", "rerank.score"])
        );
        assert_retry(&client.requests(), 2, 1000);
        let log = output.text();
        assert!(
            log.lines()
                .any(|line| line.contains(module) && line.contains(&format!("reason={reason}"))),
            "{log}"
        );
        let mut expected = vec!["models.list", "rerank.score", "rerank.score"];
        if relist {
            expected.push("models.list");
        }
        expected.push("rerank.score");
        search(&mut session, &client, Reranker::Synapse(module.into())).await;
        assert_eq!(client.calls(), calls_to(module, &expected));
    }
}

#[tokio::test(start_paused = true)]
async fn retry_requires_at_least_one_hundred_milliseconds() {
    for (module, first_ms) in [
        ("rerank-inline-99ms-left", 1401),
        ("rerank-inline-100ms-left", 1400),
    ] {
        let client = Modules::serving(module, 'a');
        let dir = tempfile::tempdir().unwrap();
        let mut session = search_session_with_memories(dir.path(), MEMORIES);
        let ordinary = search(&mut session, &client, Reranker::Off).await;
        client.score_steps([oversized(first_ms), scored(&[0.0, 1.0])]);
        let answer = search(&mut session, &client, Reranker::Synapse(module.into())).await;
        if first_ms == 1401 {
            assert_eq!(
                answer,
                format!("{ordinary}\nReranking skipped: engine_error")
            );
            assert_eq!(
                client.calls(),
                calls_to(module, &["models.list", "rerank.score"])
            );
        } else {
            let requests = client.requests();
            assert_retry(&requests, 2, 100);
            assert_prefix_rank(&answer, &requests[0]);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn non_size_refusals_never_retry_and_keep_the_ordinary_answer() {
    for (module, code) in [
        ("rerank-inline-old-queue", "queue_full"),
        ("rerank-inline-other-error", "model_loading"),
    ] {
        let client = Modules::serving(module, 'a');
        let dir = tempfile::tempdir().unwrap();
        let mut session = search_session_with_memories(dir.path(), MEMORIES);
        let ordinary = search(&mut session, &client, Reranker::Off).await;
        // Even details that would otherwise allow a cut don't make this a size refusal.
        client.score_steps((0..2).map(|_| ScoreStep::Reply(0, refused(code, token_details()))));
        for _ in 0..2 {
            let answer = search(&mut session, &client, Reranker::Synapse(module.into())).await;
            assert_eq!(
                answer,
                format!("{ordinary}\nReranking skipped: engine_error")
            );
        }
        assert_eq!(
            client.calls(),
            calls_to(module, &["models.list", "rerank.score"].repeat(2))
        );
        let requests = client.requests();
        assert_eq!(requests[0], requests[1]);
        assert_eq!(requests[0]["candidates"].as_array().unwrap().len(), 4);
        assert_eq!(requests[0]["deadline_ms"], 1500);
    }
}
