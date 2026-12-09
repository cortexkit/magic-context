//! An agent-data freeze of a chat that a harness switch holds is refused
//! `busy` with reason code `chat_held`, and is let through once the hold
//! ends.

use super::*;
use crate::agent_data::gate::import_holds::ImportClaim;
use crate::agent_data::gate::SwitchKind;

#[test]
fn a_freeze_of_a_chat_a_harness_switch_holds_is_refused_busy() {
    let journal = Journal::in_memory();
    let session = SessionRef::new("broca", "opencode2", "oc-held");
    let r = Ref::new("broca-session", "brs_held");
    const CUT: &str = "0123456789abcdef0123456789abcdef";
    for kind in [SwitchKind::Check, SwitchKind::Run] {
        let hold = journal
            .hold_for_switch(
                // A switch holds the name for every runner of it.
                &[("opencode2".into(), "oc-held".into())],
                kind,
                &SessionRef::new("thalamus-harness", "claude-code", "cc-new"),
            )
            .unwrap();
        let refusal = freeze(&journal, CUT, &r, &session).unwrap_err();
        assert_eq!(refusal.code.as_str(), "busy", "{kind:?}");
        let detail = serde_json::to_value(&refusal.detail).unwrap();
        assert_eq!(detail["refs"][0]["reason_code"], CHAT_HELD, "{detail}");
        assert!(
            journal
                .contents()
                .unwrap()
                .session("broca", "opencode2", "oc-held")
                .is_none(),
            "nothing was recorded"
        );
        drop(hold);
    }
    freeze(&journal, CUT, &r, &session).unwrap();
    // And the switch, coming second, is held out by the frozen chat.
    assert!(journal
        .hold_for_switch(
            &[("opencode2".into(), "oc-held".into())],
            SwitchKind::Check,
            &SessionRef::new("thalamus-harness", "claude-code", "cc-new"),
        )
        .is_none());
}

#[test]
fn legacy_import_and_agent_data_freeze_cannot_both_claim_a_destination_id() {
    let journal = Journal::in_memory();
    let session = SessionRef::new("broca", "opencode2", "shared-target");
    let r = Ref::new("broca-session", "target-ref");
    let take_import = || {
        journal.admit_import(("pi".into(), "legacy-source".into()), "run", || {
            Ok((
                (),
                Some(ImportClaim {
                    durable: None,
                    requested: "shared-target".into(),
                }),
            ))
        })
    };
    let (_, hold) = take_import().unwrap();
    let err = freeze(&journal, "cut", &r, &session).unwrap_err();
    assert_eq!(err.code.as_str(), "busy");
    assert_eq!(
        serde_json::to_value(err.detail).unwrap()["refs"][0]["reason_code"],
        CHAT_HELD
    );
    assert!(journal
        .hold_for_switch(
            &[("omp".into(), "shared-target".into())],
            SwitchKind::Check,
            &session
        )
        .is_none());
    drop(hold);

    freeze(&journal, "cut", &r, &session).unwrap();
    let refusal = take_import().err().expect("a frozen id cannot be imported");
    assert_eq!(refusal.code, CHAT_HELD);
}
