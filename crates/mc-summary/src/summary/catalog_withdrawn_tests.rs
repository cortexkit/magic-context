#[cfg(test)]
use super::never_ran_tests::{child, direct_model, Client};
#[cfg(test)]
use super::*;
use crate::client::ClientError;
#[cfg(test)]
use crate::summary::account_wait::{Waiting, TEST_CLOCK};
use serde_json::Value;
#[cfg(test)]
use sha2::{Digest, Sha256};

const FIXTURE: &str =
    include_str!("../../../mc-module/testdata/llm-runner-catalog-withdrawn/catalog-withdrawn.json");
#[cfg(test)]
const SUMS: &str =
    include_str!("../../../mc-module/testdata/llm-runner-catalog-withdrawn/SHA256SUMS");

pub fn vectors() -> Value {
    serde_json::from_str(FIXTURE).unwrap()
}

pub fn refusal(index: usize) -> ClientError {
    let vectors = vectors();
    let vector = &vectors["refused_sends"][index];
    let mut error = ClientError::refused(vector["code"].as_str().unwrap(), "list unavailable");
    error.detail = Some(vector["detail"].clone());
    error
}

#[test]
fn catalog_withdrawn_vectors_match_their_sum() {
    assert_eq!(
        format!("{:x}  catalog-withdrawn.json\n", Sha256::digest(FIXTURE)),
        SUMS
    );
}

#[cfg(test)]
async fn send(client: &Client, usage: &mut Option<StepUsage>) -> SummaryError {
    send_and_wait(
        client,
        &child(),
        "prompt-id",
        "prompt",
        &direct_model(&ModelRef::new("stub", "stub-model"), SendKind::TurnTwo),
        usage,
    )
    .await
    .err()
    .expect("the withdrawn catalog stops this send")
}

#[cfg(test)]
async fn assert_delay(wait: &AccountWait, short: bool) {
    assert_eq!(wait.code, "catalog_withdrawn");
    assert!(wait.refusal.is_none());
    let delay = wait.until_ms - wait.at_ms;
    if short {
        assert!((6_000..=8_000).contains(&delay), "short wait was {delay}ms");
    } else {
        assert_eq!(delay, 60_000);
    }
    let waiting = Waiting::new(wait.clone(), None);
    tokio::time::advance(Duration::from_millis(delay as u64 - 1)).await;
    assert!(waiting.holds(now_ms()));
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(!waiting.holds(now_ms()));
}

#[tokio::test(start_paused = true)]
async fn catalog_withdrawn_refusals_never_ran_and_wait_by_cause() {
    TEST_CLOCK
        .scope((1_000, Instant::now()), async {
            let vectors = vectors();
            let cases = vectors["refused_sends"].as_array().unwrap();
            for (index, vector) in cases.iter().enumerate() {
                let mut client = Client::new(vec![never_ran_tests::active()], vec![]);
                client.refuse_first = Some(refusal(index));
                let mut usage = None;
                let error = send(&client, &mut usage).await;
                let SummaryError::NeverRan(wait) = error else {
                    panic!("{}: expected NeverRan, got {error:?}", vector["name"]);
                };
                assert_delay(&wait, index == 2).await;
                assert!(usage.is_none());
                assert_eq!(client.sends.lock().unwrap().len(), 1);
                assert!(client.reads.lock().unwrap().is_empty());
            }
            let mut client = Client::new(vec![never_ran_tests::active()], vec![]);
            client.refuse_first = Some(ClientError {
                detail: Some(json!({"cause": "future_cause"})),
                ..refusal(0)
            });
            let SummaryError::NeverRan(wait) = send(&client, &mut None).await else {
                panic!("unknown cause should wait")
            };
            assert_delay(&wait, false).await;
            client.refuse_first.as_mut().unwrap().outcome_unknown = true;
            assert!(!matches!(
                send_refused(client.refuse_first.as_ref().unwrap(), SendKind::TurnTwo),
                SummaryError::NeverRan(_)
            ));
            // A fresh client sees the refusal as its first send again.
            let mut unknown = Client::new(vec![never_ran_tests::active()], vec![]);
            unknown.refuse_first = client.refuse_first;
            assert!(matches!(
                send(&unknown, &mut None).await,
                SummaryError::Uncertain(_)
            ));
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn catalog_withdrawn_terminal_vectors_wait_and_keep_own_usage() {
    TEST_CLOCK
        .scope((1_000, Instant::now()), async {
            let vectors = vectors();
            for (index, vector) in vectors["runs"].as_array().unwrap().iter().enumerate() {
                let result: RunResult = serde_json::from_value(vector["result"].clone()).unwrap();
                let status: cortexkit_role_llm_runner::run::RunStatus =
                    serde_json::from_value(vector["status"].clone()).unwrap();
                assert_eq!(
                    status.error.unwrap().cause,
                    result.error.as_ref().unwrap().cause
                );
                let proof: Option<SendReply> =
                    serde_json::from_value(vector["send_status"].clone()).unwrap();
                let mut active = SendReply::new(states::ACTIVE);
                active.run_id = Some(result.run_id.clone());
                let mut client = Client::new(vec![active], vec![result.clone()]);
                client.child_send_status_answer = proof.clone();
                // A previous turn's usage must not turn a queued send into a paid run.
                let mut previous = StepUsage::new();
                previous.prompt_tokens = Some(10);
                let mut usage = Some(previous);
                let error = send(&client, &mut usage).await;
                if proof.is_some() {
                    let SummaryError::NeverRan(wait) = error else {
                        panic!("{}: expected NeverRan, got {error:?}", vector["name"])
                    };
                    assert_eq!(*client.status_ids.lock().unwrap(), ["prompt-id"]);
                    assert_eq!(usage, Some(previous));
                    assert_delay(&wait, index == 4).await;
                } else {
                    let SummaryError::PaidThenWait { wait, .. } = error else {
                        panic!("{}: expected PaidThenWait, got {error:?}", vector["name"])
                    };
                    assert_delay(&wait, index == 2).await;
                    let usage = usage.unwrap();
                    assert_eq!(usage.prompt_tokens, Some(17_410));
                    assert_eq!(usage.cache_read_tokens, Some(16_000));
                    assert_eq!(usage.cache_write_tokens, Some(1_000));
                    assert_eq!(usage.output_tokens, Some(220));
                    assert!(client.status_ids.lock().unwrap().is_empty());
                }
                assert_eq!(client.sends.lock().unwrap().len(), 1);
            }
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn catalog_withdrawn_send_status_first_reads_the_run_cause_without_resending() {
    TEST_CLOCK
        .scope((1_000, Instant::now()), async {
            for (index, vector) in vectors()["runs"].as_array().unwrap().iter().enumerate() {
                let Some(status) = vector.get("send_status") else {
                    continue;
                };
                let status: SendReply = serde_json::from_value(status.clone()).unwrap();
                let result: RunResult = serde_json::from_value(vector["result"].clone()).unwrap();
                let run_id = result.run_id.clone();
                let client = Client::new(vec![status], vec![result]);
                let SummaryError::NeverRan(wait) = send(&client, &mut None).await else {
                    panic!("{}: send receipt should also wait", vector["name"])
                };
                assert_eq!(*client.reads.lock().unwrap(), [run_id]);
                assert_eq!(client.sends.lock().unwrap().len(), 1);
                assert_delay(&wait, index == 4).await;
            }
        })
        .await;
}

#[tokio::test]
async fn catalog_withdrawn_run_error_alone_does_not_prove_non_delivery() {
    let vector = &vectors()["runs"][0];
    let result: RunResult = serde_json::from_value(vector["result"].clone()).unwrap();
    let mut active = SendReply::new(states::ACTIVE);
    active.run_id = Some(result.run_id.clone());
    let client = Client::new(vec![active], vec![result]);
    assert!(matches!(
        send(&client, &mut None).await,
        SummaryError::PaidThenWait { .. }
    ));
    assert_eq!(client.sends.lock().unwrap().len(), 1);
    assert_eq!(*client.status_ids.lock().unwrap(), ["prompt-id"]);
}

#[tokio::test]
async fn catalog_withdrawn_receipt_for_another_run_does_not_prove_non_delivery() {
    let vectors = vectors();
    let result: RunResult = serde_json::from_value(vectors["runs"][0]["result"].clone()).unwrap();
    let receipt: SendReply =
        serde_json::from_value(vectors["runs"][4]["send_status"].clone()).unwrap();
    assert_ne!(receipt.run_id.as_deref(), Some(result.run_id.as_str()));
    let active = SendReply::new(states::ACTIVE).with_run_id(&result.run_id);
    let mut client = Client::new(vec![active], vec![result]);
    client.child_send_status_answer = Some(receipt);
    let mut usage = None;
    let error = send(&client, &mut usage).await;
    assert!(
        matches!(&error, SummaryError::PaidThenWait { wait, .. } if wait.code == "catalog_withdrawn"),
        "{error:?}"
    );
    assert!(usage.is_none());
    assert_eq!(*client.status_ids.lock().unwrap(), ["prompt-id"]);
    assert_eq!(client.sends.lock().unwrap().len(), 1);
}
