//! `spend_check_unavailable` and `spending_unsettled`: a runner could not learn
//! in time whether the person's spending limits leave room (llm-runner §9.36
//! and §9.38). The withdrawn model list, which takes the same ways, has its
//! own recorded cases in `catalog_withdrawn_tests.rs`.

use super::never_ran_tests::{active, child, direct_model, Client};
use super::*;

/// What a runner answers for a paid run that it gave up for one cause.
struct Case {
    hold: Hold,
    /// The words were queued and stay so while the runner asks.
    queued: SendReply,
    /// They were given back.
    receipt: SendReply,
    /// The run ended before, or after, its first step.
    unstarted: RunResult,
    started: RunResult,
    says: &'static str,
}

macro_rules! recorded {
    ($set:literal, $hold:expr, $says:literal, [$queued:literal, $receipt:literal, $unstarted:literal, $started:literal]) => {
        Case {
            hold: $hold,
            queued: recorded!($set, $queued),
            receipt: recorded!($set, $receipt),
            unstarted: recorded!($set, $unstarted),
            started: recorded!($set, $started),
            says: $says,
        }
    };
    ($set:literal, $hold:expr, $says:literal) => {
        recorded!(
            $set,
            $hold,
            $says,
            [
                "queued.session.send",
                "unstarted.session.send_status",
                "unstarted.run.result",
                "started.run.result"
            ]
        )
    };
    ($set:literal, $name:literal) => {
        serde_json::from_str(include_str!(concat!(
            "../../../mc-module/testdata/",
            $set,
            "/",
            $name,
            ".json"
        )))
        .unwrap()
    };
}

/// Model Runner's answers, then those of Third-Party Harnesses, which name
/// their causes, too.
fn cases() -> [Case; 4] {
    [
        recorded!("broca-spend-check-v1", Hold::SpendCheck, "spending limits"),
        recorded!(
            "broca-spending-unsettled-v1",
            Hold::Unsettled,
            "earlier spending"
        ),
        recorded!(
            "thalamus-spend-check-v1.1",
            Hold::SpendCheck,
            "spending limits",
            [
                "queued.session-send.reply",
                "unstarted.session-send-status.reply",
                "unstarted.run-result.reply",
                "started.run-result.reply"
            ]
        ),
        // Here `unstarted.run-result` is a run whose words are in the chat.
        recorded!(
            "thalamus-spending-unsettled-v1.1",
            Hold::Unsettled,
            "earlier spending",
            [
                "queued.session-send.reply",
                "unstarted.session-send-status.reply",
                "undelivered.run-result.reply",
                "started.run-result.reply"
            ]
        ),
    ]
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
    .expect("nobody knew whether the limits leave room")
}

fn a_minute(wait: &AccountWait, hold: Hold) {
    assert_eq!(wait.code, hold.code());
    assert_eq!(wait.until_ms - wait.at_ms, 60_000);
    // It is no limit: nothing says that one is reached.
    assert!(wait.spend_limit().is_none());
}

#[tokio::test(start_paused = true)]
async fn a_send_that_was_not_taken_counts_as_never_run() {
    for case in cases() {
        for kind in [SendKind::TurnOne, SendKind::TurnTwo, SendKind::Dream] {
            let (run, receipt) = (&case.unstarted, &case.receipt);
            // Refused at once.
            let mut refused = Client::new(vec![active()], vec![]);
            refused.refuse_first = Some(ClientError::refused(case.hold.code(), "not now"));
            // Taken at first, and given back after the runner's wait.
            let given_back = Client::new(vec![receipt.clone()], vec![run.clone()]);
            // The run says it first, and the receipt proves it.
            let mut proven = Client::new(vec![started(run)], vec![run.clone()]);
            proven.child_send_status_answer = Some(receipt.clone());
            // Queued meanwhile: the same send is asked about, no other one. A
            // runner that names the run at once is asked for its end instead.
            let mut queued = Client::new(
                vec![case.queued.clone(), receipt.clone()],
                vec![run.clone()],
            );
            queued.child_send_status_answer = Some(receipt.clone());
            let sent = if case.queued.run_id.is_some() { 1 } else { 2 };
            for (client, asked) in [(refused, 1), (given_back, 1), (proven, 1), (queued, sent)] {
                let error = send(&client, kind).await;
                let SummaryError::NeverRan(wait) = &error else {
                    panic!("{:?} {kind:?}: {error:?}", case.hold);
                };
                a_minute(wait, case.hold);
                let sends = client.sends.lock().unwrap();
                assert_eq!(sends.len(), asked, "{:?} {kind:?}", case.hold);
                assert!(sends
                    .iter()
                    .all(|(_, send)| send.send_id == sends[0].1.send_id));
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn words_that_are_in_the_chat_already_are_neither_a_failure_nor_sent_again() {
    for case in cases() {
        // Neither no receipt nor one for something else proves that the words
        // stayed out.
        let mut other = case.receipt.clone();
        other.reason = Some("session_closed".into());
        for receipt in [None, Some(other)] {
            let run = &case.unstarted;
            let mut client = Client::new(vec![started(run)], vec![run.clone()]);
            client.child_send_status_answer = receipt;
            let error = send(&client, SendKind::TurnTwo).await;
            let SummaryError::AccountWait(wait) = &error else {
                panic!("{:?}: {error:?}", case.hold);
            };
            a_minute(wait, case.hold);
            assert_eq!(error.hold(), Some(case.hold));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_run_that_was_cut_off_after_a_step_was_paid() {
    for case in cases() {
        let run = &case.started;
        let client = Client::new(vec![started(run)], vec![run.clone()]);
        let error = send(&client, SendKind::Dream).await;
        let SummaryError::PaidThenWait { error, wait } = &error else {
            panic!("{:?}: {error:?}", case.hold);
        };
        a_minute(wait, case.hold);
        assert!(error.contains(case.says), "{error}");
    }
}
