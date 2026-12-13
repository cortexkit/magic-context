use super::*;
use cortexkit_role_llm_runner::{
    retract::{RetractReply, RetractRequest},
    send::states,
    send_status::SendStatusRequest,
};

#[derive(Default)]
pub(super) struct Recorded {
    pub(super) enabled: bool,
    refuse: bool,
    checked: Vec<String>,
    retracted: Vec<Vec<u8>>,
}

impl Recorded {
    pub(super) fn status(
        &mut self,
        key: &SessionRef,
        request: SendStatusRequest,
    ) -> Result<SendReply, ClientError> {
        assert_eq!(*key, source());
        let submission = match request.send_id.as_str() {
            "mc.clock_note:counter:7" => "clock-queued",
            "mc.reduce.reminder:counter:8" => "reminder-queued",
            other => panic!("unexpected status for {other}"),
        };
        self.checked.push(request.send_id);
        Ok(SendReply::new(states::PENDING).with_submission_id(submission))
    }

    pub(super) fn retract(
        &mut self,
        key: &SessionRef,
        request: RetractRequest,
    ) -> Result<RetractReply, ClientError> {
        assert_eq!(*key, source());
        self.retracted.push(serde_json::to_vec(&request).unwrap());
        if self.refuse {
            Err(ClientError::refused(
                "scope_owner_mismatch",
                "the runner refused withdrawal",
            ))
        } else {
            Ok(serde_json::from_slice(br#""retracted""#).unwrap())
        }
    }
}

fn seed(fixture: &Fixture, refuse: bool) -> Arc<crate::store::Store> {
    let store = fixture.module.serving_store().unwrap();
    let mut state = store.load(&source()).unwrap();
    let now = crate::clock_note::now_ms();
    state.clock_note.last_sent_ms = Some(now);
    state.reminder_counter = 8;
    state.reminder_records = serde_json::from_value(json!({
        "clock": {"send_id": "mc.clock_note:counter:7", "sent_at_ms": now,
            "expires_at_ms": now + 60_000, "ride_only": {"submission_id": "clock-queued"}},
        "ordinary": {"send_id": "mc.reduce.reminder:counter:8", "fate": "unknown",
            "expires_at_ms": now + 60_000, "ride_only": {"submission_id": "reminder-queued"}},
    }))
    .unwrap();
    store.save(&source(), &state).unwrap();
    *fixture.lists.idle_sends.lock().unwrap() = Recorded {
        enabled: true,
        refuse,
        ..Default::default()
    };
    store
}

fn assert_both(fixture: &Fixture) {
    let calls = fixture.lists.idle_sends.lock().unwrap();
    let mut checked = calls.checked.clone();
    checked.sort();
    assert_eq!(
        checked,
        ["mc.clock_note:counter:7", "mc.reduce.reminder:counter:8"]
    );
    let mut retracted = calls.retracted.clone();
    retracted.sort();
    assert_eq!(
        retracted,
        [
            br#"{"submission_id":"clock-queued"}"#.to_vec(),
            br#"{"submission_id":"reminder-queued"}"#.to_vec(),
        ]
    );
}

#[tokio::test]
async fn wrapup_retracts_both_kinds_of_pending_sends_of_a_cold_chat() {
    let _serial = SERIAL.lock().await;
    let fixture = wrapup_service_tests::cold_chat().await;
    let store = seed(&fixture, false);
    let answer = wrapup_service_tests::settle_wrapup(&fixture, "idle")
        .await
        .unwrap();
    assert_eq!(answer["outcome"], "scheduled");
    assert_both(&fixture);
    let state = store.load(&source()).unwrap();
    assert_eq!(state.clock_note.last_sent_ms, None);
    assert!(!state.reminder_records.has_ride_sends());
}

#[tokio::test]
async fn move_check_retract_refusals_do_not_change_the_check_or_cadence() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    let store = seed(&fixture, true);
    let before = store.load(&source()).unwrap();
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("idle")).await.unwrap(),
        ok_check()
    );
    assert_both(&fixture);
    let after = store.load(&source()).unwrap();
    assert_eq!(after.clock_note, before.clock_note);
    assert_eq!(after.reminder_records, before.reminder_records);
}
