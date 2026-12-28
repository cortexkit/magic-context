//! A message that Model Runner keeps queued while the credential vault
//! restarts: `pending` with the reason, for five minutes at most, and
//! `not_delivered` if the vault doesn't come back. The answers are recordings
//! of Model Runner's serving code (`testdata/broca-vault-wait-v1`).

use super::never_ran_tests::{active, child, completed, direct_model, Client};
use super::*;
use cortexkit_role_llm_runner::run::RunStatus;
use cortexkit_role_llm_runner::send_status::SendStatusReply;

fn answer(name: &str) -> Value {
    let path = format!(
        "{}/testdata/broca-vault-wait-v1/{name}.json",
        env!("MC_MODULE_MANIFEST_DIR")
    );
    let body: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect(&path)).expect(&path);
    body["result"].clone()
}

/// The same words again and a question about them: both answers of one moment.
fn replies(moment: &str) -> [SendReply; 2] {
    let status: SendStatusReply =
        serde_json::from_value(answer(&format!("{moment}.session_send_status"))).unwrap();
    [
        serde_json::from_value(answer(&format!("{moment}.session_send"))).unwrap(),
        status,
    ]
}

#[test]
fn vault_wait_is_an_ordinary_pending_send_that_keeps_its_reason() {
    for reply in replies("waiting") {
        assert_eq!(reply.state, send_states::PENDING);
        assert_eq!(named_send_run(&reply), None);
        assert_eq!(
            serde_json::to_value(&reply).unwrap()["send_awaits"],
            answer("waiting.session_send")["send_awaits"]
        );
    }
}

#[tokio::test(start_paused = true)]
async fn vault_wait_that_ends_undelivered_sends_the_words_once_more_under_a_new_id() {
    let [waiting, _] = replies("waiting");
    let [ended, asked] = replies("ended");
    assert_eq!(ended, asked);
    for send in [
        SendKind::TurnOne,
        SendKind::TurnTwo,
        SendKind::FactCheck,
        SendKind::Dream,
    ] {
        let client = Client::new(
            vec![waiting.clone(), waiting.clone(), ended.clone(), active()],
            vec![completed("summary")],
        );
        let model = ModelRef::new("provider", "model");
        let reply = send_and_wait(
            &client,
            &child(),
            "first",
            "prompt",
            &direct_model(&model, send),
            &mut None,
        )
        .await
        .unwrap();
        assert_eq!(reply.text, "summary", "{send:?}");
        let sends = client.sends.lock().unwrap();
        let ids: Vec<_> = sends.iter().map(|(_, send)| &send.send_id).collect();
        assert_eq!(ids.len(), 4, "{send:?}");
        assert!(ids[0] == ids[1] && ids[1] == ids[2] && ids[2] != ids[3]);
        assert_eq!(
            *client.reads.lock().unwrap(),
            ["run"],
            "the run that never started isn't followed"
        );
    }
}

#[test]
fn vault_wait_run_that_never_started_is_no_failed_attempt() {
    let status: RunStatus = serde_json::from_value(answer("ended.run_status")).unwrap();
    assert_eq!(status.state, states::ERROR);
    let error: RunError =
        serde_json::from_value(answer("ended.run_status")["error"].clone()).unwrap();
    let run = RunResult::new("sample-waiting-run", states::ERROR).with_error(error);
    assert_eq!(never_started(&run), Some(CREDENTIAL_VAULT_UNAVAILABLE));
}
