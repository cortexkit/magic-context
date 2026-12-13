//! Reader check for Model Runner `send_awaits` samples, version 1.
//!
//! A send stored during Model Runner's restart drain answers `pending` with a
//! new `send_awaits` member (`party: "runner"`, `reason: "runner_restart"`,
//! `since_ms`, `deadline_ms`) on `session.send` and `session.send_status`
//! (llm-runner 0.10.27 §9). The module decodes those replies with llm-runner
//! 0.10.12's `SendReply`, which has no such member: its hand-written
//! `Deserialize` impl reads only the members it knows and ignores the rest,
//! so the new member must decode exactly like the old replies, with the same
//! send-wait outcome. These tests pin that case by case, through the same
//! types and classifier production uses — no test-local decoders.
//!
//! The `before` and `after` captures are different runs, so their opaque
//! `submission_id` and `run_id` values differ. What is pinned is the
//! classification the send-wait loop acts on: `pending` without a run id
//! replays the identical send id until the runner names a run; `active` with
//! a run id follows that run.

use super::*;
use cortexkit_role_llm_runner::send_status::SendStatusReply;

const SAMPLES: &str = "broca-send-awaits-v1";

/// The `result` member of one captured body: what the runner answered inside
/// the reply envelope, which the transport strips before `SendReply` sees it.
fn answer(name: &str) -> Value {
    let path = format!("{}/testdata/{SAMPLES}/{name}", env!("CARGO_MANIFEST_DIR"));
    let body: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect(&path)).expect(&path);
    body.get("result").cloned().unwrap_or(Value::Null)
}

/// Decode a `session.send` body with the reader production uses: the same
/// `SendReply` type `SubcRunnerClient::send` returns.
fn send_reply(name: &str) -> SendReply {
    serde_json::from_value(answer(name)).expect(name)
}

/// Decode a `session.send_status` body with the reader production uses: the
/// same `SendStatusReply` type `SubcRunnerClient::send_status` returns.
fn send_status_reply(name: &str) -> SendStatusReply {
    serde_json::from_value(answer(name)).expect(name)
}

/// The classified outcome the send-wait loop acts on must match, member for
/// member, except for the opaque ids, which differ between captures.
fn assert_same_outcome(before: &SendReply, after: &SendReply, case: &str) {
    assert_eq!(before.state, after.state, "{case}: state");
    assert_eq!(
        before.submission_id.is_some(),
        after.submission_id.is_some(),
        "{case}: submission_id presence"
    );
    assert_eq!(
        before.run_id.is_some(),
        after.run_id.is_some(),
        "{case}: run_id presence"
    );
    assert_eq!(before.reason, after.reason, "{case}: reason");
    assert_eq!(
        before.pause_reason, after.pause_reason,
        "{case}: pause_reason"
    );
    assert_eq!(before.delivered, after.delivered, "{case}: delivered");
    assert_eq!(before.slot, after.slot, "{case}: slot");
    assert_eq!(
        before.baseline.is_some(),
        after.baseline.is_some(),
        "{case}: baseline presence"
    );
    // The same retry-or-wait behaviour: a named run is followed, anything
    // else replays the identical send id. `named_send_run` is the classifier
    // the send-wait loop itself calls.
    assert_eq!(
        named_send_run(before).is_some(),
        named_send_run(after).is_some(),
        "{case}: run classification"
    );
}

/// The new member arrives on the wire but is ignored, never stored: decoding
/// keeps every known member and drops what it does not know.
fn assert_send_awaits_ignored(after: &SendReply, name: &str) {
    let wire = answer(name);
    let awaits = wire
        .get("send_awaits")
        .expect("the after body carries send_awaits");
    assert_eq!(
        awaits.get("party").and_then(Value::as_str),
        Some("runner"),
        "{name}: send_awaits.party"
    );
    assert_eq!(
        awaits.get("reason").and_then(Value::as_str),
        Some("runner_restart"),
        "{name}: send_awaits.reason"
    );
    let since_ms = awaits
        .get("since_ms")
        .and_then(Value::as_u64)
        .expect("send_awaits.since_ms");
    let deadline_ms = awaits
        .get("deadline_ms")
        .and_then(Value::as_u64)
        .expect("send_awaits.deadline_ms");
    assert!(
        since_ms < deadline_ms,
        "{name}: the restart wait ends after it starts"
    );
    // The replacement process reports the first drain's timestamps, not its
    // own: every pending after-body shares one wait window.
    assert_eq!(since_ms, 1797191953751, "{name}: send_awaits.since_ms");
    assert_eq!(
        deadline_ms, 1797192103748,
        "{name}: send_awaits.deadline_ms"
    );
    let decoded = serde_json::to_value(after).expect("a reply serializes");
    assert!(
        !decoded
            .as_object()
            .expect("a reply is an object")
            .contains_key("send_awaits"),
        "{name}: the unknown member is ignored, not kept"
    );
}

#[test]
fn send_awaits_drain_pending_waits_like_before() {
    for file in ["drain-send.json", "drain-send-status.json"] {
        let (before, after) = if file.ends_with("send-status.json") {
            (
                send_status_reply(&format!("before/{file}")),
                send_status_reply(&format!("after/{file}")),
            )
        } else {
            (
                send_reply(&format!("before/{file}")),
                send_reply(&format!("after/{file}")),
            )
        };
        assert_eq!(
            before.state,
            send_states::PENDING,
            "{file}: before is pending"
        );
        assert!(
            before.submission_id.is_some(),
            "{file}: before names its submission"
        );
        assert!(before.run_id.is_none(), "{file}: before names no run");
        assert_send_awaits_ignored(&after, &format!("after/{file}"));
        assert_same_outcome(&before, &after, file);
        // No run to follow: the wait loop replays the identical send id until
        // the runner names one.
        assert_eq!(named_send_run(&after), None, "{file}: still waiting");
    }
}

#[test]
fn send_awaits_recovered_pending_waits_like_before() {
    for file in ["recovered-send.json", "recovered-send-status.json"] {
        let (before, after) = if file.ends_with("send-status.json") {
            (
                send_status_reply(&format!("before/{file}")),
                send_status_reply(&format!("after/{file}")),
            )
        } else {
            (
                send_reply(&format!("before/{file}")),
                send_reply(&format!("after/{file}")),
            )
        };
        assert_eq!(
            before.state,
            send_states::PENDING,
            "{file}: before is pending"
        );
        assert!(
            before.submission_id.is_some(),
            "{file}: before names its submission"
        );
        assert!(before.run_id.is_none(), "{file}: before names no run");
        assert_send_awaits_ignored(&after, &format!("after/{file}"));
        assert_same_outcome(&before, &after, file);
        assert_eq!(named_send_run(&after), None, "{file}: still waiting");
    }
}

#[test]
fn send_awaits_started_active_follows_the_run_like_before() {
    let (before, after) = (
        send_reply("before/started-send.json"),
        send_reply("after/started-send.json"),
    );
    assert_same_outcome(&before, &after, "started-send.json");
    let (before, after) = (
        send_status_reply("before/started-send-status.json"),
        send_status_reply("after/started-send-status.json"),
    );
    assert_same_outcome(&before, &after, "started-send-status.json");
    for (era, reply) in [("before", &before), ("after", &after)] {
        assert_eq!(reply.state, states::ACTIVE, "{era}: the run started");
        assert!(reply.run_id.is_some(), "{era}: the reply names the run");
        assert_eq!(
            named_send_run(reply).map(str::to_owned),
            reply.run_id.clone(),
            "{era}: the wait follows that run"
        );
        // The first send of the session admits it: its reply carries what was
        // frozen, in both builds.
        assert!(
            reply.baseline.is_some(),
            "{era}: the admission facts ride along"
        );
    }
    // The started replies carry no restart wait in either build.
    for name in ["after/started-send.json", "after/started-send-status.json"] {
        assert!(
            answer(name).get("send_awaits").is_none(),
            "{name}: no wait once the run started"
        );
    }
}

#[test]
fn send_awaits_bodies_match_their_published_hashes() {
    use sha2::{Digest, Sha256};
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join(SAMPLES);
    for line in std::fs::read_to_string(root.join("SHA256SUMS"))
        .expect("SHA256SUMS reads")
        .lines()
    {
        let (expected, name) = line.split_once("  ").expect("a hash line");
        let bytes = std::fs::read(root.join(name)).expect(name);
        // Every body decodes through its own reader as it is hashed: an
        // unknown member such as `send_awaits` must never break a decode.
        let wire: Value = serde_json::from_slice(&bytes).expect(name);
        let result = wire.get("result").cloned().unwrap_or(Value::Null);
        if name.ends_with("send-status.json") {
            let _: SendStatusReply = serde_json::from_value(result).expect(name);
        } else {
            let _: SendReply = serde_json::from_value(result).expect(name);
        }
        assert_eq!(format!("{:x}", Sha256::digest(bytes)), expected, "{name}");
    }
}
