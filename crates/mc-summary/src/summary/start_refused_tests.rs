//! A queued send whose own run the runner refused to start (`not_delivered`
//! with `start_refused`), with Model Runner's recorded answers.

use super::never_ran_tests::{child, direct_model, Client};
use super::*;

macro_rules! recorded {
    ($name:literal) => {
        serde_json::from_str(include_str!(concat!(
            "../../../mc-module/testdata/broca-wait-for-account-v1-pretag/",
            $name,
            ".json"
        )))
        .unwrap()
    };
}

fn queued() -> SendReply {
    SendReply::new(send_states::PENDING).with_submission_id("queued-words")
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
    .expect("the runner refused the start")
}

/// Every send has the first one's ID, so no words went out a second time.
fn asked_about_one_send(client: &Client, times: usize) {
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), times);
    assert!(sends.iter().all(|(_, send)| send.send_id == "prompt-id"));
}

const KINDS: [SendKind; 3] = [SendKind::TurnOne, SendKind::TurnTwo, SendKind::Dream];

#[tokio::test(start_paused = true)]
async fn a_full_account_is_waited_for_until_it_is_free_again() {
    for kind in KINDS {
        let refused: SendReply = recorded!("ordinary-transient-send-repeat");
        let mut run: RunResult = recorded!("ordinary-transient-run-result");
        // The recording's own moment has passed.
        let free_at = now_ms() + 600_000;
        let error = run.error.as_mut().unwrap();
        error.resets_at_ms = Some(free_at as _);
        error.detail.as_mut().unwrap()["routing_detail"]["reset_at_ms"] = json!(free_at);
        run.awaits.as_mut().unwrap().next_ms = Some(free_at as _);
        let client = Client::new(vec![queued(), refused], vec![run]);

        let error = send(&client, kind).await;
        let SummaryError::AccountWait(wait) = &error else {
            panic!("{kind:?}: {error:?}");
        };
        assert!(
            (wait.until_ms - free_at).abs() < 5_000,
            "{kind:?}: waits {} ms too long",
            wait.until_ms - free_at
        );
        asked_about_one_send(&client, 2);
    }
}

#[tokio::test(start_paused = true)]
async fn a_final_refusal_fails_with_the_runs_own_cause() {
    for kind in KINDS {
        let refused: SendReply = recorded!("ordinary-permanent-send-repeat");
        let run: RunResult = recorded!("ordinary-permanent-run-result");
        let client = Client::new(vec![queued(), refused], vec![run]);

        let error = send(&client, kind).await;
        // A failure, so that the next model gets its turn, and no wait.
        assert!(
            matches!(error, SummaryError::Failed(_) | SummaryError::RunFailed(_)),
            "{kind:?}: {error:?}"
        );
        assert!(
            error
                .to_string()
                .contains("refused to choose a provider account"),
            "{kind:?}: {error}"
        );
        asked_about_one_send(&client, 2);
    }
}

#[tokio::test(start_paused = true)]
async fn without_its_run_a_refused_start_is_a_failure_and_not_sent_again() {
    for kind in KINDS {
        let mut refused: SendReply = recorded!("ordinary-permanent-send-repeat");
        refused.run_id = None;
        let client = Client::new(vec![queued(), refused], vec![]);

        let error = send(&client, kind).await;
        assert!(
            !matches!(
                error,
                SummaryError::NeverRan(_) | SummaryError::AccountWait(_)
            ),
            "{kind:?}: {error:?}"
        );
        assert!(error.to_string().contains("start_refused"), "{error}");
        asked_about_one_send(&client, 2);
    }
}

#[test]
fn the_receipt_names_the_refused_run() {
    let receipts: [SendReply; 3] = [
        recorded!("ordinary-transient-send-status"),
        recorded!("ordinary-permanent-send-status"),
        recorded!("send-status-not-delivered"),
    ];
    for receipt in receipts {
        assert!(receipt.run_id.is_some());
        assert_eq!(named_send_run(&receipt), receipt.run_id.as_deref());
    }
}
