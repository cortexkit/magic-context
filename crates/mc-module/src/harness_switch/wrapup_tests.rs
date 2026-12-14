//! The wire words of `wrapup.start`'s refusals: one table over every reason
//! the code gives.

use super::*;

/// Every reason maps to a design word; `not_ready` says whether a repeat
/// can help (`retry: true` only for states that end by themselves), and its
/// `retry: false` forms name their cause.
#[test]
fn every_reason_has_its_wire_word() {
    use SwitchWrapupRefusal as Why;
    for why in Why::ALL {
        let refusal = wrapup_refusal(why);
        let expected = match why {
            Why::NotCompacting | Why::SummarizerDisabled => (SUMMARIZER_OFF, None),
            Why::Suspended => (SUMMARIZER_OFF, Some(json!({"cause": "runner_refused"}))),
            Why::NoSafeBoundary => (NO_SAFE_BOUNDARY, None),
            Why::TranscriptBehind => (
                NOT_READY,
                Some(json!({"retry": false, "cause": "transcript_behind"})),
            ),
            Why::MissingProjectFolder => (
                NOT_READY,
                Some(json!({"retry": false, "cause": "missing_project_folder"})),
            ),
            Why::IndexNotReady
            | Why::ViewUnknown
            | Why::ViewPending
            | Why::ShortOfMoveFloor
            | Why::ShortOfNumbersFloor
            | Why::SaveFailed => (NOT_READY, Some(json!({"retry": true}))),
        };
        assert_eq!((refusal.code.as_str(), refusal.detail), expected, "{why:?}");
    }
    // A retire of the chat's agent, for every switch operation: closed is
    // the operator mover's word; deciding ends within the retire's round,
    // and an erase ends with its attempt, so a repeat helps for both.
    use crate::agent_data::gate::Retired;
    for state in [
        Retired::Deciding,
        Retired::Erasing,
        Retired::Deleting,
        Retired::Deleted,
    ] {
        let refusal = super::super::retire_refusal("oc-synthetic", state);
        let expected = match state {
            Retired::Deciding => (CHAT_HELD, Some(json!({"cause": "retire_deciding"}))),
            Retired::Erasing => (CHAT_HELD, Some(json!({"cause": "erasing"}))),
            Retired::Deleting | Retired::Deleted => (super::super::SESSION_RETIRED, None),
        };
        assert_eq!(
            (refusal.code.as_str(), refusal.detail),
            expected,
            "{state:?}"
        );
    }
}
