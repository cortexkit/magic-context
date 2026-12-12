use std::path::Path;

use cortexkit_role_llm_runner::send::SendReply;
use sha2::{Digest, Sha256};

use super::{attempt_on, states, AwaitParty, RunResult, RunStatus, Runner, SummaryError};
use crate::summary::persistent_reasoning_corpus::{corpus, reply, sample};

#[path = "persistent_reasoning_compaction_tests.rs"]
mod compaction;

const API_STATUS: &str = "api_deadline.run_status.json";
const CHATGPT_STATUS: &str = "chatgpt.run_status.json";

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn assert_manifest(version: &str, expected: &str) {
    let Some(dir) = corpus(version) else { return };
    let sums = sample(&dir, "SHA256SUMS");
    assert_eq!(sha256(&sums), expected, "v{version}/SHA256SUMS");
    for line in std::str::from_utf8(&sums).unwrap().lines() {
        let (expected, name) = line.split_once("  ").expect("`sum  name` line");
        assert_eq!(sha256(&sample(&dir, name)), expected, "v{version}/{name}");
    }
}

#[test]
fn shared_samples_match_the_pinned_manifests() {
    assert_manifest(
        "1",
        "eb34890187770246fa658e29a72cd5e584e7ce0e899f43b999b61f4bc61c6b17",
    );
    assert_manifest(
        "1.1",
        "0e36f983a7c65f9c99c8a02c8271d93fbbcf50704d95685eba41ec0ff519fe55",
    );
    assert_manifest(
        "1.2",
        "bb7cf37b3074486358d744c20b2a8d65279087ed13f275aacf39a2f5b371c60e",
    );
}

fn api_status(dir: &Path) -> RunStatus {
    let status: RunStatus = reply(dir, API_STATUS);
    assert_eq!(status.state, states::ERROR, "{}", dir.display());
    assert_eq!(status.awaits.as_ref().unwrap().party, AwaitParty::Nobody);
    let error = status.error.as_ref().unwrap();
    assert_eq!(error.class, "permanent");
    assert_eq!(error.provider_code, "reasoning_deadline");
    assert_eq!(status.usage.as_ref().unwrap().steps, 2);
    status
}

#[test]
fn api_run_status_reads_the_permanent_reasoning_deadline() {
    for dir in ["1", "1.2"].into_iter().filter_map(corpus) {
        api_status(&dir);
    }
}

#[test]
fn chatgpt_run_status_reads_the_completed_clock_run() {
    for dir in ["1", "1.2"].into_iter().filter_map(corpus) {
        let status: RunStatus = reply(&dir, CHATGPT_STATUS);
        assert_eq!(status.state, states::COMPLETED, "{}", dir.display());
        assert!(status.error.is_none());
        assert!(status.awaits.is_none());
        assert_eq!(status.usage.unwrap().steps, 2);
    }
}

#[tokio::test(start_paused = true)]
async fn summarizer_does_not_retry_the_permanent_reasoning_deadline() {
    let Some(dir) = corpus("1") else { return };
    let status = api_status(&dir);

    // The sample is a status reply, not a result reply. Pass its decoded
    // terminal facts to the summarizer without claiming to decode a result.
    let mut result = RunResult::new("r1", status.state);
    result.awaits = status.awaits;
    result.error = status.error;
    result.usage = status.usage;
    assert_no_retry(result).await;
}

fn terminal_runner(result: RunResult) -> Runner {
    let mut send = SendReply::new(states::ACTIVE);
    send.run_id = Some(result.run_id.clone());
    let client = Runner::ended(result);
    client.send_answers.lock().unwrap().push_back(Ok(send));
    client
}

async fn assert_no_retry(result: RunResult) {
    let run_id = result.run_id.clone();
    let message = result.error.as_ref().unwrap().message.clone();
    let client = terminal_runner(result);

    let error = attempt_on(&client, tokio::time::Instant::now() + super::RUN_TIMEOUT)
        .await
        .expect_err("the summarizer must stop on the permanent error");
    assert!(matches!(error, SummaryError::Failed(detail) if detail.contains(&message)));
    assert_eq!(*client.sends.lock().unwrap(), 1);
    assert_eq!(*client.polled_ids.lock().unwrap(), [run_id]);
    assert_eq!(*client.cancelled.lock().unwrap(), 0);
}

#[tokio::test(start_paused = true)]
async fn api_run_result_is_a_permanent_reasoning_deadline_without_retry() {
    for dir in ["1.1", "1.2"].into_iter().filter_map(corpus) {
        let result: RunResult = reply(&dir, "api_deadline.run_result.json");
        assert_eq!(result.state, states::ERROR, "{}", dir.display());
        assert_eq!(result.awaits.as_ref().unwrap().party, AwaitParty::Nobody);
        let error = result.error.as_ref().unwrap();
        assert_eq!(error.class, "permanent");
        assert_eq!(error.provider_code, "reasoning_deadline");
        assert_eq!(result.usage.as_ref().unwrap().steps, 2);
        assert_no_retry(result).await;
    }
}

#[tokio::test(start_paused = true)]
async fn chatgpt_run_result_returns_the_reply_after_the_clock_calls() {
    for dir in ["1.1", "1.2"].into_iter().filter_map(corpus) {
        let result: RunResult = reply(&dir, "chatgpt.run_result.json");
        assert_eq!(result.state, states::COMPLETED, "{}", dir.display());
        assert!(result.error.is_none());
        assert_eq!(result.final_message.as_ref().unwrap().ordinal, 4);
        let run_id = result.run_id.clone();
        let client = terminal_runner(result);
        let (text, _) = attempt_on(&client, tokio::time::Instant::now() + super::RUN_TIMEOUT)
            .await
            .expect("the summarizer must return the completed reply");
        assert_eq!(text, "Measured; the work took under a second.");
        assert_eq!(*client.sends.lock().unwrap(), 1);
        assert_eq!(*client.polled_ids.lock().unwrap(), [run_id]);
        assert_eq!(*client.cancelled.lock().unwrap(), 0);
    }
}
