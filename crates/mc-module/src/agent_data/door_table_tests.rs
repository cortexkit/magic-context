use super::*;

const BUSY: &str = r#"{"error":{"code":"busy","message":"A restore is in progress","class":"retry","retry_after_ms":250,"detail":{}}}"#;
const RECOVERY_PENDING: &str = r#"{"error":{"code":"restore_recovery_pending","message":"The last restore did not finish","class":"stop","detail":{}}}"#;

// Match the transport's projection of an Engram refusal into DoorRefusal.
fn refusal(frame: &str) -> DoorRefusal {
    let envelope: Value = serde_json::from_str(frame).unwrap();
    let body: subc_protocol::ErrorBody = serde_json::from_value(envelope["error"].clone()).unwrap();
    DoorRefusal {
        code: body.code,
        message: body.message,
        detail: body.detail,
    }
}

pub(in crate::agent_data) fn busy(method: &str) -> DoorError {
    DoorError::refused(method, &refusal(BUSY))
}

pub(in crate::agent_data) fn recovery_pending(method: &str) -> DoorError {
    DoorError::refused(method, &refusal(RECOVERY_PENDING))
}

#[test]
fn door_maintenance_source_table_classifies_both_refusals() {
    let busy = busy("session.offsets");
    let pending = recovery_pending("session.offsets");
    // Busy also matches the fallback; check that it has a deliberate row.
    assert!(ANSWERS.contains(&(busy.code.as_str(), Unavailable, Unavailable)));
    for op in [Op::Prepare, Op::Export] {
        assert_eq!(answer(op, &busy.code), Unavailable);
        assert!(matches!(answer(op, &pending.code), Fault(_)));
    }
}

#[test]
fn door_maintenance_source_table_defaults_to_unavailable() {
    for op in [Op::Prepare, Op::Export] {
        assert_eq!(answer(op, "a_future_door_code"), Unavailable);
    }
}

#[test]
fn door_maintenance_cut_read_table_classifies_both_refusals() {
    let busy = busy("session.read");
    let pending = recovery_pending("session.read");
    assert!(CUT_ANSWERS.contains(&(busy.code.as_str(), CutAnswer::Unavailable)));
    assert_eq!(cut_answer(&busy.code), CutAnswer::Unavailable);
    assert!(matches!(cut_answer(&pending.code), CutAnswer::Fault(_)));
}

#[test]
fn door_maintenance_cut_read_table_defaults_to_unavailable() {
    assert_eq!(cut_answer("a_future_door_code"), CutAnswer::Unavailable);
}
