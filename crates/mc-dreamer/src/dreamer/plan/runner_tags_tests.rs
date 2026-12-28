use serde_json::{json, Map, Value};

use super::runner_tags::adopted;
use crate::client::ClientError;
use crate::dreamer::plan::{plan, Reader, ReaderTool};

fn reading() -> Map<String, Value> {
    let tools =
        [("grep", "code.search/v1"), ("read", "code.read/v1")].map(|(name, tag)| ReaderTool {
            name: name.into(),
            capabilities: vec![tag.into()],
        });
    let plan = plan(&tools, &Reader::open("aft"), "magic-context", "Read.").unwrap();
    plan.as_object().unwrap().clone()
}

/// The refusal of 27 Dec 2026, with `differences` in place of its own.
fn stale(differences: Value) -> ClientError {
    let mut error = ClientError::refused(
        "plan_stale",
        "the plan no longer matches what its providers answer",
    );
    error.detail = Some(json!({"differences": differences}));
    error
}

fn tags(tool: &str, expected: &[&str], got: &[&str]) -> Value {
    json!({"kind": "capabilities", "provider": "aft", "tool": tool, "expected": expected, "got": got})
}

#[test]
fn the_plan_takes_the_tags_that_the_runner_got() {
    let read = tags(
        "read",
        &["code.read/v1"],
        &["output.read/v1", "code.read/v1"],
    );
    let grep = tags(
        "grep",
        &["code.search/v1"],
        &["code.search/v1", "output.read/v1"],
    );
    let before = reading();
    let after = adopted(&before, &stale(json!([grep, read]))).unwrap();
    assert_eq!(
        after["composition"]["providers"][0],
        json!({"provider": "aft", "tools": [
            {"name": "grep", "capabilities": ["code.search/v1", "output.read/v1"]},
            {"name": "read", "capabilities": ["code.read/v1", "output.read/v1"]},
        ]})
    );
    // What the runner checks first: the digest is that of the new list.
    let digest = cortexkit_role_tool_provider::catalog::composition_digest(&after["composition"]);
    assert_eq!(after["composition_digest"], json!(digest.unwrap()));
    assert_ne!(after["composition_digest"], before["composition_digest"]);
    for same in ["tool_items", "system_text_items", "step_transform_items"] {
        assert_eq!(after[same], before[same], "{same}");
    }
}

#[test]
fn every_other_refusal_keeps_the_task_from_being_sent_again() {
    let harmless = || {
        tags(
            "read",
            &["code.read/v1"],
            &["code.read/v1", "output.read/v1"],
        )
    };
    for (why, differences) in [
        ("nothing named", json!([])),
        (
            "a tag of a tool that writes",
            json!([tags(
                "read",
                &["code.read/v1"],
                &["code.read/v1", "code.edit/v1"]
            )]),
        ),
        (
            "a tool that the plan doesn't have",
            json!([tags("bash", &[], &["output.read/v1"])]),
        ),
        (
            "another difference beside it",
            json!([harmless(), {"kind": "missing", "provider": "aft", "tool": "grep"}]),
        ),
        (
            "another provider",
            json!([{"kind": "capabilities", "provider": "other", "tool": "read", "expected": [], "got": []}]),
        ),
        (
            "unreadable tags",
            json!([{"kind": "capabilities", "provider": "aft", "tool": "read", "got": [1]}]),
        ),
    ] {
        assert!(adopted(&reading(), &stale(differences)).is_none(), "{why}");
    }
    let mut other = stale(json!([harmless()]));
    other.code = Some("fetch_unavailable".into());
    assert!(adopted(&reading(), &other).is_none(), "another code");
    let mut lost = stale(json!([harmless()]));
    lost.outcome_unknown = true;
    assert!(
        adopted(&reading(), &lost).is_none(),
        "the send may have arrived"
    );
}
