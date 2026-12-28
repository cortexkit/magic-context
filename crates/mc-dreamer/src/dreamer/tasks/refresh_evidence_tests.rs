use cortexkit_role_llm_runner::finish::Finish;
use cortexkit_role_llm_runner::run::{states, RunResult};
use cortexkit_role_llm_runner::tool_calls::{outcomes, RunToolCall, ToolCallsPage};
use serde_json::json;

use super::*;
use crate::client::ClientError;
use crate::dreamer::run::{
    self,
    tests::{completed, reading_client, Ends},
    TaskRun,
};

const ANSWER: &str = "Read from the code.";
const REPLY: &str = r#"{"answer":"Read from the code."}"#;

fn page(outcome: &str, bytes: Option<u64>) -> ToolCallsPage {
    let mut call = RunToolCall::new("call", "any-tool", json!({}), outcome, 1);
    call.result_bytes = bytes;
    ToolCallsPage::new("run", vec![call])
}

async fn refresh(
    result: RunResult,
    capability: bool,
    pages: Vec<Result<ToolCallsPage, ClientError>>,
    expected_after: &[Option<&str>],
    expected_applied: Option<bool>,
) {
    let store = store();
    store
        .db
        .with_connection(|conn| insert_primer(conn, &primer(1), "active"));
    let batch = RefreshBatch {
        primer: primer(1),
        system: "Investigate first.".into(),
        message: "What did you find?".into(),
        allowed: true,
    };
    let demand = crate::routing::DREAM_DEMANDS
        .iter()
        .find(|demand| demand.kind == KIND)
        .unwrap();
    let job = TaskRun {
        demand,
        run_id: "17",
        project_root: store.dir.path().to_str().unwrap(),
        reader: Some(&crate::dreamer::run::tests::AFT),
        remaining_tokens: u64::MAX,
        attribution: None,
    };
    let mut client = reading_client(&["p/a"], &[Ends::Result(Box::new(result))]);
    client.tool_calls_available = capability;
    client.tool_calls_pages.lock().unwrap().extend(pages);

    let reply = run::run(&client, &job, &batch).await;
    if let Some(expected) = expected_applied {
        let applied = store.db.with_connection(|conn| {
            let tx = conn.transaction().unwrap();
            let applied = batch.apply(&tx, &reply.unwrap(), 17).unwrap();
            tx.commit().unwrap();
            applied
        });
        assert_eq!(
            (applied.proposed, applied.applied),
            (1, usize::from(expected))
        );
        assert_eq!(applied.dropped.len(), usize::from(!expected));
        if expected {
            assert_eq!(store.stored(1).0, ANSWER);
        } else {
            assert_eq!(store.stored(1), ("It works.".into(), Some(200), 200));
        }
    } else {
        assert!(
            reply.is_err(),
            "the child did not complete with a usable answer"
        );
    }

    let requests = client.tool_calls_requests.lock().unwrap();
    let sends = client.sends.lock().unwrap();
    assert_eq!(requests.len(), expected_after.len());
    for ((child, request), expected) in requests.iter().zip(expected_after) {
        assert_eq!(child, &sends[0].0);
        assert_eq!(request.run_id, "run");
        assert_eq!(request.after.as_deref(), *expected);
        assert!(request.limit.is_some());
    }
}

fn with_steps() -> RunResult {
    let mut result = completed(REPLY, None);
    let mut usage = cortexkit_role_llm_runner::usage::RunUsage::default();
    usage.steps = 3;
    result.usage = Some(usage);
    result
}

#[tokio::test(start_paused = true)]
async fn refresher_does_not_apply_when_every_call_failed() {
    refresh(
        with_steps(),
        true,
        vec![Ok(page(outcomes::FAILED, Some(12)))],
        &[None],
        Some(false),
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn refresher_does_not_apply_when_every_call_was_refused() {
    refresh(
        with_steps(),
        true,
        vec![Ok(page(outcomes::REFUSED, Some(30)))],
        &[None],
        Some(false),
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn refresher_does_not_apply_when_calls_were_not_executed() {
    refresh(
        with_steps(),
        true,
        vec![Ok(page(outcomes::NOT_EXECUTED, Some(21)))],
        &[None],
        Some(false),
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn refresher_accepts_a_succeeded_call_without_size_metadata() {
    refresh(
        completed(REPLY, None),
        true,
        vec![Ok(page(outcomes::SUCCEEDED, None))],
        &[None],
        Some(true),
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn refresher_accepts_a_succeeded_call_with_size_metadata() {
    refresh(
        completed(REPLY, None),
        true,
        vec![Ok(page(outcomes::SUCCEEDED, Some(10)))],
        &[None],
        Some(true),
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn refresher_accepts_a_succeeded_image_call() {
    // The runner reports success for images exactly as it does for text.
    let image = RunToolCall::new("call", "image-reader", json!({}), outcomes::SUCCEEDED, 1);
    refresh(
        completed(REPLY, None),
        true,
        vec![Ok(ToolCallsPage::new("run", vec![image]))],
        &[None],
        Some(true),
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn refresher_follows_the_opaque_cursor_and_stops_on_success() {
    let first = page("a_future_outcome", Some(11)).with_next("first:opaque cursor");
    let second = page(outcomes::SUCCEEDED, None).with_next("unused");
    refresh(
        completed(REPLY, None),
        true,
        vec![Ok(first), Ok(second)],
        &[None, Some("first:opaque cursor")],
        Some(true),
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn refresher_does_not_query_or_apply_if_the_capability_is_absent() {
    refresh(with_steps(), false, vec![], &[], Some(false)).await;
}

#[tokio::test(start_paused = true)]
async fn refresher_does_not_apply_when_the_tool_calls_request_is_refused() {
    let refusal = ClientError::refused("not_permitted", "unlogged reason");
    refresh(with_steps(), true, vec![Err(refusal)], &[None], Some(false)).await;
}

#[tokio::test(start_paused = true)]
async fn refresher_does_not_apply_when_the_tool_calls_request_fails() {
    let failure = ClientError::unanswered("unlogged reason");
    refresh(with_steps(), true, vec![Err(failure)], &[None], Some(false)).await;
}

#[tokio::test(start_paused = true)]
async fn refresher_does_not_query_tool_calls_if_the_child_did_not_finish() {
    for result in [
        RunResult::new("run", states::ERROR),
        RunResult::new("run", states::INTERRUPTED),
        RunResult::new("run", states::MAX_STEPS),
        completed(REPLY, Some(Finish::Length)),
    ] {
        refresh(result, true, vec![], &[], None).await;
    }
}
