//! A message whose model can't be used: its provider has no sign-in left, or
//! no model of that name exists. The next model of the plan does the work, at
//! once. The answers are recordings of Model Runner's serving code
//! (`testdata/broca-model-refused-v1`). A request whose earlier spending
//! approval no longer covers it ends the same way
//! (`testdata/broca-spending-placement-v1`): it is never repeated under the
//! old approval, and the next request asks for the cost of today.

use super::never_ran_tests::{active, completed, Client};
use super::*;
use cortexkit_role_llm_runner::run::RunStatus;

const CASES: [&str; 2] = ["provider_not_signed_in", "model_unknown"];

fn recorded(name: &str) -> Vec<u8> {
    recorded_in("broca-model-refused-v1", name)
}

fn recorded_in(set: &str, name: &str) -> Vec<u8> {
    let path = format!(
        "{}/testdata/{set}/{name}.reply.json",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(&path).unwrap_or_else(|error| panic!("{path}: {error}"))
}

fn result(name: &str) -> Value {
    serde_json::from_slice::<Value>(&recorded(name)).unwrap()["result"].clone()
}

/// The first model is refused or its run ends so; both models are asked, one
/// time each and without a pause between them.
async fn the_next_model_is_asked(client: Client, case: &str) {
    let start = tokio::time::Instant::now();
    let _ = run(&client, None, &account_wait_send_tests::job()).await;
    let sends = client.sends.lock().unwrap();
    let decisions: Vec<_> = sends
        .iter()
        .map(|(_, send)| &send.route_decision_id)
        .collect();
    assert!(decisions.len() >= 2, "{case}: {decisions:?}");
    assert_ne!(decisions[0], decisions[1], "{case}");
    assert_eq!(start.elapsed(), Duration::ZERO, "{case}"); // timing-ok: tokio's paused clock, which moves only by the waits asked for
    let reports = client.report_bodies.lock().unwrap();
    assert_eq!(
        reports[0]["outcome"],
        serde_json::to_value(Outcome::Failed).unwrap(),
        "{case}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_message_refused_for_its_model_goes_to_the_next_model_at_once() {
    for case in CASES {
        let refusal = crate::transport::send_refusal_from_wire_for_test(&recorded(&format!(
            "{case}.session.send"
        )));
        assert_eq!(refusal.code.as_deref(), Some(case));
        let mut client = Client::new(vec![active()], vec![completed("not a summary")]);
        client.refuse_first = Some(refusal);
        the_next_model_is_asked(client, case).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_waiting_message_refused_for_its_model_goes_to_the_next_model_at_once() {
    for case in CASES {
        let status: RunStatus =
            serde_json::from_value(result(&format!("{case}.run.status"))).unwrap();
        assert_eq!(status.state, states::ERROR);
        let error: RunError =
            serde_json::from_value(result(&format!("{case}.run.result"))["error"].clone()).unwrap();
        assert_eq!(error.provider_code, case);
        let ended = RunResult::new("run", states::ERROR).with_error(error);
        // It is this model that failed, not a wait that ends by itself.
        assert_eq!(never_started(&ended), None, "{case}");
        let client = Client::new(vec![active()], vec![ended, completed("not a summary")]);
        the_next_model_is_asked(client, case).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_request_whose_spending_approval_changed_is_not_repeated() {
    const SET: &str = "broca-spending-placement-v1";
    const CODE: &str = "account_selection_final";
    let refusal = crate::transport::send_refusal_from_wire_for_test(&recorded_in(
        SET,
        "placement.session.send",
    ));
    assert_eq!(refusal.code.as_deref(), Some(CODE));
    let mut client = Client::new(vec![active()], vec![completed("not a summary")]);
    client.refuse_first = Some(refusal);
    the_next_model_is_asked(client, "refused at once").await;

    // Refused after it had waited behind another turn, and after a restart
    // in the middle of a pause.
    for case in ["placement", "resumed"] {
        let reply: Value =
            serde_json::from_slice(&recorded_in(SET, &format!("{case}.run.result"))).unwrap();
        let error: RunError = serde_json::from_value(reply["result"]["error"].clone()).unwrap();
        assert_eq!(error.provider_code, CODE, "{case}");
        let ended = RunResult::new("run", states::ERROR).with_error(error);
        assert_eq!(never_started(&ended), None, "{case}");
        let client = Client::new(vec![active()], vec![ended, completed("not a summary")]);
        the_next_model_is_asked(client, case).await;
    }
}
