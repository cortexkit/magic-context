//! `spend_check_unavailable`: for a minute nobody could check the person's
//! spending limits (llm-runner §9.36). The withdrawn model list, which takes
//! the same ways, has its own recorded cases in `catalog_withdrawn_tests.rs`.

use cortexkit_role_budget::SPEND_CHECK_UNAVAILABLE;

use super::never_ran_tests::{active, child, direct_model, Client};
use super::*;

/// Recorded at Model Runner 0.10.94: a paid run whose limits nobody could
/// check for a minute.
macro_rules! recorded {
    ($name:literal) => {
        serde_json::from_str(include_str!(concat!(
            "../../testdata/broca-spend-check-v1/",
            $name,
            ".json"
        )))
        .unwrap()
    };
}

/// The run that ended before, or after, its first step.
fn ended(steps: bool) -> RunResult {
    if steps {
        recorded!("started.run.result")
    } else {
        recorded!("unstarted.run.result")
    }
}

fn started(run: &RunResult) -> SendReply {
    SendReply::new(states::ACTIVE).with_run_id(run.run_id.clone())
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
        let receipt: SendReply = recorded!("unstarted.session.send_status");
        let given_back = Client::new(vec![receipt.clone()], vec![ended(false)]);
        // The run says it first, and the receipt proves it.
        let mut proven = Client::new(vec![started(&ended(false))], vec![ended(false)]);
        proven.child_send_status_answer = Some(receipt.clone());
        // Queued for the minute: the same send is asked about, no other one.
        let queued = Client::new(
            vec![recorded!("queued.session.send"), receipt],
            vec![ended(false)],
        );
        for (client, asked) in [(refused, 1), (given_back, 1), (proven, 1), (queued, 2)] {
            let error = send(&client, kind).await;
            let SummaryError::NeverRan(wait) = &error else {
                panic!("{kind:?}: {error:?}");
            };
            a_minute(wait);
            let sends = client.sends.lock().unwrap();
            assert_eq!(sends.len(), asked, "{kind:?}");
            assert!(sends
                .iter()
                .all(|(_, send)| send.send_id == sends[0].1.send_id));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn words_that_are_in_the_chat_already_are_neither_a_failure_nor_sent_again() {
    // Neither no receipt nor one for something else proves that the words
    // stayed out.
    let mut other: SendReply = recorded!("unstarted.session.send_status");
    other.reason = Some("session_closed".into());
    for receipt in [None, Some(other)] {
        let mut client = Client::new(vec![started(&ended(false))], vec![ended(false)]);
        client.child_send_status_answer = receipt;
        let error = send(&client, SendKind::TurnTwo).await;
        let SummaryError::AccountWait(wait) = &error else {
            panic!("{error:?}");
        };
        a_minute(wait);
        assert_eq!(error.hold(), Some(Hold::SpendCheck));
    }
}

#[tokio::test(start_paused = true)]
async fn a_run_that_was_cut_off_after_a_step_was_paid() {
    let client = Client::new(vec![started(&ended(true))], vec![ended(true)]);
    let error = send(&client, SendKind::Dream).await;
    let SummaryError::PaidThenWait { error, wait } = &error else {
        panic!("{error:?}");
    };
    a_minute(wait);
    assert!(error.contains("spending limits"), "{error}");
}
