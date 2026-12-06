//! An agent-data install (staging an import) of a chat that a harness
//! switch holds is refused `busy` with reason code `chat_held`, before
//! anything is staged, and is let through once the hold ends.

use super::*;
use crate::agent_data::gate::SwitchKind;

#[test]
fn an_install_of_a_chat_a_harness_switch_holds_is_refused_busy() {
    let journal = crate::agent_data::Journal::in_memory();
    let session = cortexkit_role_compaction::read::SessionRef::new("broca", "opencode2", "oc-held");
    let r = cortexkit_role_agent_data::refs::Ref::new("broca-session", "brs_held");
    const CUT: &str = "0123456789abcdef0123456789abcdef";
    let idle = |_: &cortexkit_role_compaction::read::SessionRef| false;
    for kind in [SwitchKind::Check, SwitchKind::Run] {
        let hold = journal
            .hold_for_switch(
                &[("opencode2".into(), "oc-held".into())],
                kind,
                &cortexkit_role_compaction::read::SessionRef::new(
                    "thalamus-harness",
                    "claude-code",
                    "cc-new",
                ),
            )
            .unwrap();
        let contents = journal.contents().unwrap();
        let refusal = may_stage(&contents, journal.gate(), CUT, &r, &session, &idle).unwrap_err();
        assert_eq!(refusal.code.as_str(), "busy", "{kind:?}");
        let detail = serde_json::to_value(&refusal.detail).unwrap();
        assert_eq!(
            detail["refs"][0]["reason_code"],
            super::super::source::CHAT_HELD,
            "{detail}"
        );
        drop(hold);
    }
    let contents = journal.contents().unwrap();
    may_stage(&contents, journal.gate(), CUT, &r, &session, &idle).unwrap();
}
