use cortexkit_role_llm_runner::run::{states, RunStatus};
use cortexkit_role_llm_runner::send::{states as send_states, SendReply};

use super::*;

#[tokio::test]
async fn service_tier_spec_refuses_an_unknown_level() {
    let fixture = Fixture::new();
    let mut spec = fixture.spec_value();
    spec["service_tier"] = json!("express");
    let error = fixture.start(&spec).await.err().expect("refused spec");
    assert!(error.contains("service_tier must be one of standard, fast, ultrafast"));
    assert!(!fixture.out.exists());
}

#[tokio::test]
async fn service_tier_is_top_level_on_the_first_keeper_send() {
    for tier in ["standard", "fast", "ultrafast"] {
        let fixture = Fixture::new();
        let mut spec = fixture.spec_value();
        spec["service_tier"] = json!(tier);
        let client = fixture.run(spec, Ends::Reply("")).await;
        let sends = client.sends.lock().unwrap();
        assert_eq!(sends.len(), 1);
        assert_eq!(
            serde_json::to_value(&sends[0].1).unwrap()["service_tier"],
            tier
        );
        assert_eq!(fixture.output("run.json")["service_tier_requested"], tier);
    }
}

#[tokio::test]
async fn service_tier_stays_on_the_pending_replay() {
    let fixture = Fixture::new();
    let mut spec = fixture.spec_value();
    spec["service_tier"] = json!("ultrafast");
    let client = fixture
        .run_with(spec, Ends::Reply(""), |client| {
            client
                .send_replies
                .lock()
                .unwrap()
                .push_back(SendReply::new(send_states::PENDING).with_submission_id("queued"));
        })
        .await;
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[0].0.session, sends[1].0.session);
    assert_eq!(
        serde_json::to_value(&sends[1].1).unwrap()["service_tier"],
        "ultrafast"
    );
    assert_eq!(
        serde_json::to_vec(&sends[0].1).unwrap(),
        serde_json::to_vec(&sends[1].1).unwrap()
    );
}

#[tokio::test]
async fn service_tier_stays_on_the_not_delivered_resend() {
    let fixture = Fixture::new();
    let mut spec = fixture.spec_value();
    spec["service_tier"] = json!("ultrafast");
    let client = fixture
        .run_with(spec, Ends::Reply(""), |client| {
            client
                .send_replies
                .lock()
                .unwrap()
                .push_back(SendReply::new(send_states::NOT_DELIVERED));
        })
        .await;
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[0].0.session, sends[1].0.session);
    assert_eq!(
        serde_json::to_value(&sends[1].1).unwrap()["service_tier"],
        "ultrafast"
    );
    assert_eq!(
        sends[1].1.send_id,
        format!("{}:not-delivered:1", sends[0].1.send_id)
    );
    assert_eq!(fixture.output("run.json")["stop"], "model_finished");
}

fn status(applied: Option<&str>) -> RunStatus {
    let mut usage = RunUsage::default();
    usage.service_tier_applied = applied.map(str::to_owned);
    usage.service_tier_served = Some("provider-value".into());
    let mut status = RunStatus::new(states::COMPLETED);
    status.usage = Some(usage);
    status
}

#[tokio::test]
async fn service_tier_applied_comes_from_run_status_even_without_a_request() {
    for requested in [None, Some("ultrafast")] {
        let fixture = Fixture::new();
        let mut spec = fixture.spec_value();
        if let Some(tier) = requested {
            spec["service_tier"] = json!(tier);
        }
        fixture
            .run_with(spec, Ends::Reply(""), |client| {
                client.status = Some(status(Some("fast")));
            })
            .await;
        let run = fixture.output("run.json");
        assert_eq!(
            run.get("service_tier_requested").and_then(Value::as_str),
            requested
        );
        assert_eq!(run["service_tier_applied"], "fast");
        assert!(run.get("service_tier_served").is_none());
    }
}

#[tokio::test]
async fn service_tier_applied_is_absent_when_run_status_has_only_served_tier() {
    let fixture = Fixture::new();
    let mut spec = fixture.spec_value();
    spec["service_tier"] = json!("ultrafast");
    fixture
        .run_with(spec, Ends::Reply(""), |client| {
            client.status = Some(status(None));
        })
        .await;
    let run = fixture.output("run.json");
    assert_eq!(run["service_tier_requested"], "ultrafast");
    assert!(run.get("service_tier_applied").is_none());
    assert!(run.get("service_tier_served").is_none());
}

#[tokio::test(start_paused = true)]
async fn service_tier_refusal_is_recorded_promptly_without_a_model_call_or_fallback() {
    for reason in ["unsupported_tier", "run_tier_fixed"] {
        let fixture = Fixture::new();
        let mut spec = fixture.spec_value();
        spec["service_tier"] = json!("ultrafast");
        let started = tokio::time::Instant::now();
        let client = fixture
            .run_with(spec, Ends::Reply("must not run"), |client| {
                let mut refusal = crate::client::ClientError::refused(
                    "invalid_params",
                    "invalid request parameters",
                );
                refusal.detail = Some(json!({"field": "service_tier", "reason": reason}));
                client.send_errors.lock().unwrap().push_back(refusal);
                client
                    .route_script
                    .lock()
                    .unwrap()
                    .extend([Ok("p/a"), Ok("p/b")]);
            })
            .await;
        // The lab joins its blocking work. The paused clock detects a timer
        // delaying the refusal, not a slow file or database operation.
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the refusal ends the lab without waiting for the run deadline"
        );
        let run = fixture.output("run.json");
        assert_eq!(run["stop"], "refusal");
        assert_eq!(
            run["send_refusal"],
            json!({"code": "invalid_params", "field": "service_tier", "reason": reason})
        );
        assert_eq!(run["service_tier_requested"], "ultrafast");
        assert!(run.get("service_tier_applied").is_none());
        assert_eq!(run["sent"], false);
        assert_eq!(run["steps"], 0);
        assert_eq!(run["usage"]["total"], Value::Null);
        assert_eq!(client.selects.lock().unwrap().len(), 1);
        assert_eq!(client.sends.lock().unwrap().len(), 1);
        assert_eq!(client.ends.lock().unwrap().len(), 1);
    }
}
