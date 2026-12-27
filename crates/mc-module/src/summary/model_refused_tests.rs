//! A message whose model can't be used: its provider has no sign-in left, or
//! no model of that name exists. The next model of the plan does the work, at
//! once. The answers are recordings of Model Runner's serving code
//! (`testdata/broca-model-refused-v1`). A request whose earlier spending
//! approval no longer covers it (`spending_placement_changed` on
//! `account_selection_final`, `testdata/broca-spending-placement-v1`) is the
//! exception: nothing else is asked just then, and a later new request asks
//! for the cost of today. Every other `account_selection_final` still moves
//! on to the next model at once.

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
async fn a_request_whose_spending_approval_changed_stops_instead_of_asking_the_next_model() {
    const SET: &str = "broca-spending-placement-v1";
    const CODE: &str = "account_selection_final";
    let refusal = crate::transport::send_refusal_from_wire_for_test(&recorded_in(
        SET,
        "placement.session.send",
    ));
    assert_eq!(refusal.code.as_deref(), Some(CODE));
    let mut client = Client::new(vec![active()], vec![completed("not a summary")]);
    client.refuse_first = Some(refusal);
    let error = run(&client, None, &account_wait_send_tests::job())
        .await
        .unwrap_err();
    let SummaryError::NeverRan(wait) = &error else {
        panic!("direct: expected a placement hold, got {error:?}");
    };
    assert!(wait.is_placement_changed());
    assert_eq!(wait.until_ms - wait.at_ms, 10 * 60 * 1000);
    assert_eq!(
        client.sends.lock().unwrap().len(),
        1,
        "no second model asked"
    );
    assert_eq!(client.selections.lock().unwrap().len(), 1);
    {
        let reports = client.report_bodies.lock().unwrap();
        assert!(
            reports.len() == 1
                && reports[0]["outcome"] == serde_json::to_value(Outcome::Cancelled).unwrap(),
            "the refusal is not reported as a model failure: {reports:?}"
        );
    }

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
        let result = run(&client, None, &account_wait_send_tests::job()).await;
        let Err(SummaryError::NeverRan(wait)) = &result else {
            panic!("{case}: expected a placement hold, got {result:?}");
        };
        assert!(wait.is_placement_changed(), "{case}");
        assert_eq!(
            client.sends.lock().unwrap().len(),
            1,
            "{case}: no second model"
        );
        assert_eq!(client.selections.lock().unwrap().len(), 1, "{case}");
        let reports = client.report_bodies.lock().unwrap();
        assert!(
            reports
                .iter()
                .all(|r| r["outcome"] == serde_json::to_value(Outcome::Cancelled).unwrap()),
            "{case}: {reports:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn other_account_selection_final_causes_still_ask_the_next_model() {
    // The ordinary final selection refusal with no cause at all.
    let plain =
        account_wait_send_tests::refused_send("4_account_selection_final_no_hint.new.plan.json");
    assert_eq!(plain.code.as_deref(), Some("account_selection_final"));
    let mut client = Client::new(vec![active()], vec![completed("not a summary")]);
    client.refuse_first = Some(plain);
    the_next_model_is_asked(client, "final without cause").await;

    let ended = account_wait_send_tests::refused_run(
        "5_queued_account_selection_final.new.run_status.json",
    );
    let client = Client::new(vec![active()], vec![ended, completed("not a summary")]);
    the_next_model_is_asked(client, "queued final without cause").await;

    // The placement recording's message and detail, with any other cause:
    // the cause string decides, never the English text.
    let mut body: Value = serde_json::from_slice(&recorded_in(
        "broca-spending-placement-v1",
        "placement.session.send",
    ))
    .unwrap();
    body["detail"]["cause"] = serde_json::json!("some_newer_cause");
    let refusal =
        crate::transport::send_refusal_from_wire_for_test(&serde_json::to_vec(&body).unwrap());
    let mut client = Client::new(vec![active()], vec![completed("not a summary")]);
    client.refuse_first = Some(refusal);
    the_next_model_is_asked(client, "other cause on placement text").await;
}
