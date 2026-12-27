//! `spend_check_unavailable`: for a minute nobody could check the person's
//! spending limits (llm-runner §9.36). The withdrawn model list, which takes
//! the same ways, has its own recorded cases in `catalog_withdrawn_tests.rs`.

use cortexkit_role_budget::SPEND_CHECK_UNAVAILABLE;

use super::never_ran_tests::{active, child, direct_model, Client};
use super::*;

const RUN: &str = "run-1";

fn ended(steps: bool) -> RunResult {
    let mut result = json!({
        "run_id": RUN, "state": "error",
        "error": {"class": "transient", "provider_code": SPEND_CHECK_UNAVAILABLE,
                  "message": "spending limits can't be checked at the moment"},
    });
    if steps {
        result["usage"] = json!({"prompt_tokens": 17, "output_tokens": 2});
    }
    serde_json::from_value(result).unwrap()
}

fn started() -> SendReply {
    SendReply::new(states::ACTIVE).with_run_id(RUN)
}

async fn send(client: &Client, send: SendKind) -> SummaryError {
    send_and_wait(
        client,
        &child(),
        "prompt-id",
        "prompt",
        &direct_model(&ModelRef::new("stub", "stub-model"), send),
        &mut None,
    )
    .await
    .err()
    .expect("nobody could check the limits")
}

fn a_minute(wait: &AccountWait) {
    assert_eq!(wait.code, SPEND_CHECK_UNAVAILABLE);
    assert_eq!(wait.until_ms - wait.at_ms, 60_000);
    // It is no limit: nothing says that one is reached.
    assert!(wait.spend_limit().is_none());
}

#[tokio::test(start_paused = true)]
async fn a_send_that_was_not_taken_counts_as_never_run() {
    for kind in [SendKind::TurnOne, SendKind::TurnTwo, SendKind::Dream] {
        // Refused at once.
        let mut refused = Client::new(vec![active()], vec![]);
        refused.refuse_first = Some(ClientError::refused(SPEND_CHECK_UNAVAILABLE, "away"));
        // Taken at first, and given back after the runner's minute.
        let receipt = SendReply::new(send_states::NOT_DELIVERED)
            .with_reason(SPEND_CHECK_UNAVAILABLE)
            .with_run_id(RUN);
        let given_back = Client::new(vec![receipt.clone()], vec![ended(false)]);
        // The run says it first, and the receipt proves it.
        let mut proven = Client::new(vec![started()], vec![ended(false)]);
        proven.child_send_status_answer = Some(receipt);
        for client in [refused, given_back, proven] {
            let error = send(&client, kind).await;
            let SummaryError::NeverRan(wait) = &error else {
                panic!("{kind:?}: {error:?}");
            };
            a_minute(wait);
            assert_eq!(client.sends.lock().unwrap().len(), 1, "{kind:?}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn words_that_are_in_the_chat_already_are_neither_a_failure_nor_sent_again() {
    let client = Client::new(vec![started()], vec![ended(false)]);
    let error = send(&client, SendKind::TurnTwo).await;
    let SummaryError::AccountWait(wait) = &error else {
        panic!("{error:?}");
    };
    a_minute(wait);
    assert_eq!(error.hold(), Some(Hold::SpendCheck));
}

#[tokio::test(start_paused = true)]
async fn a_run_that_was_cut_off_after_a_step_was_paid() {
    let client = Client::new(vec![started()], vec![ended(true)]);
    let error = send(&client, SendKind::Dream).await;
    let SummaryError::PaidThenWait { error, wait } = &error else {
        panic!("{error:?}");
    };
    a_minute(wait);
    assert!(error.contains("spending limits"), "{error}");
}
