use super::*;
use cortexkit_role_llm_runner::delivery_order::render;

const MINUTE: u64 = 60_000;

#[test]
fn the_note_renders_as_the_runner_renders_a_utc_minute() {
    // The llm-runner contract's datetime-slot sample (cortexkit-role-llm-runner
    // 0.8.62): 1795042320 seconds is Wed 18 Nov 22:52Z.
    let rendered = render(&[template()], &note(1_795_042_320_999), |_| None).unwrap();
    assert_eq!(rendered, "Now: Wed 18 Nov 22:52Z");
    // Day, hour and minute are zero-padded; seconds are dropped.
    let rendered = render(&[template()], &note(90_061_000), |_| None).unwrap();
    assert_eq!(rendered, "Now: Fri 02 Jan 01:01Z");
    // A send names the template by id and digest, with the time in whole
    // seconds.
    let used = note(1_795_042_320_999);
    assert_eq!(used.id, TEMPLATE);
    assert_eq!(used.digest, template_digest(&template()));
    assert_eq!(used.slots["now"], json!(1_795_042_320_u64));
}

#[test]
fn the_template_is_the_contract_clock_notice_under_ck_mc_s_id() {
    let value = serde_json::to_value(template()).unwrap();
    assert_eq!(
        value,
        json!({
            "id": TEMPLATE,
            "text": "Now: {now}",
            "slots": {"now": {"type": "datetime", "format": "utc_minute"}},
        })
    );
}

#[test]
fn delivery_lists_turn_system_only_for_a_runner_that_declares_it() {
    assert_eq!(delivery(true), vec![Mode::TurnSystem, Mode::ToolResult]);
    assert_eq!(delivery(false), vec![Mode::ToolResult]);
}

#[test]
fn intervals_are_minutes_or_hours_or_off() {
    for (text, minutes) in [
        ("10m", 10),
        ("30m", 30),
        ("42m", 42),
        ("1h", 60),
        ("2h", 120),
        (" 15m ", 15),
    ] {
        assert_eq!(
            parse_interval(&json!(text)),
            Ok(Some(minutes * MINUTE)),
            "{text}"
        );
    }
    assert_eq!(parse_interval(&json!(false)), Ok(None));
}

#[test]
fn every_other_interval_is_refused_with_a_message_naming_the_key() {
    for value in [
        json!(true),
        json!(30),
        json!("30"),
        json!("30s"),
        json!("1d"),
        json!("0m"),
        json!("-5m"),
        json!("1.5h"),
        json!("m"),
        json!("30 m"),
        json!("30M"),
        json!(""),
        json!(null),
        json!({"minutes": 30}),
        json!("99999999999999999999m"),
    ] {
        let error = parse_interval(&value).expect_err(&value.to_string());
        assert!(
            error.starts_with("clock_note must be false or a duration"),
            "{error}"
        );
        assert!(error.contains(&value.to_string()), "{error}");
    }
}

#[test]
fn a_session_without_a_note_is_due_at_once() {
    assert!(State::default().due(1_000, DEFAULT_INTERVAL_MS));
}

#[test]
fn a_note_is_due_again_only_after_the_interval() {
    let state = State {
        last_sent_ms: Some(10 * MINUTE),
        refused: false,
    };
    assert!(!state.due(10 * MINUTE, 30 * MINUTE));
    assert!(!state.due(39 * MINUTE + 59_999, 30 * MINUTE));
    assert!(state.due(40 * MINUTE, 30 * MINUTE));
    assert!(state.due(90 * MINUTE, 30 * MINUTE));
    // A clock set back before the last note makes one due, so a wrong time
    // is corrected at once rather than kept until the clock catches up.
    assert!(state.due(5 * MINUTE, 30 * MINUTE));
}

#[test]
fn a_refused_plan_stops_notes_whatever_the_time() {
    let state = State {
        last_sent_ms: None,
        refused: true,
    };
    assert!(!state.due(u64::MAX / 2, MINUTE));
}

#[test]
fn the_state_survives_saving_and_leaves_no_trace_while_empty() {
    assert_eq!(serde_json::to_value(State::default()).unwrap(), json!({}));
    let state = State {
        last_sent_ms: Some(42),
        refused: true,
    };
    let saved = serde_json::to_string(&state).unwrap();
    assert_eq!(saved, r#"{"last_sent_ms":42,"refused":true}"#);
    assert_eq!(serde_json::from_str::<State>(&saved).unwrap(), state);
}

#[test]
fn only_a_refusal_naming_the_template_means_the_plan_lacks_it() {
    let refusal = |code: &str, detail: Option<Value>| crate::client::ClientError {
        detail,
        ..crate::client::ClientError::refused(code, "refused")
    };
    assert!(plan_lacks_template(&refusal(
        "invalid_params",
        Some(json!({"field": "template"}))
    )));
    assert!(!plan_lacks_template(&refusal(
        "invalid_params",
        Some(json!({"field": "delivery"}))
    )));
    assert!(!plan_lacks_template(&refusal("invalid_params", None)));
    assert!(!plan_lacks_template(&refusal(
        "delivery_unsupported",
        Some(json!({"field": "template"}))
    )));
    assert!(!plan_lacks_template(&crate::client::ClientError::new(
        "connection lost"
    )));
}
