//! Model Runner's (Broca's) recorded run error for a media limit, read with
//! the contract type the child-run readers use.

use std::path::Path;

use cortexkit_role_llm_runner::run::{states, RunError, RunResult};
use cortexkit_role_llm_runner::wire::read_reply;
use serde_json::{json, Value};

use crate::summary::run::SummaryError;

use super::runner::child_wait_error;
use super::{sample, sha256, RUNNER};

const SET: &str = "broca-media-limit-error-1203";

fn broca(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join(SET)
        .join(name);
    std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

#[test]
fn broca_samples_match_their_pins() {
    let sums = broca("SHA256SUMS");
    assert_eq!(
        sha256(&sums),
        "444641bbb81764462dbdbd3fb9e06b7781ad1cae61e82573f3745989cf42ab70",
        "{SET}/SHA256SUMS"
    );
    for line in std::str::from_utf8(&sums).unwrap().lines() {
        let (sum, name) = line.split_once("  ").expect("`sum  name` line");
        assert_eq!(sha256(&broca(name)), sum, "{SET}/{name}");
    }
}

#[test]
fn both_error_objects_decode_and_serialize_back_unchanged() {
    for name in ["before.json", "after.json"] {
        let bytes = broca(name);
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let error: RunError =
            serde_json::from_slice(&bytes).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(error.class, "permanent", "{name}");
        assert_eq!(error.status, Some(413), "{name}");
        // Nothing the runner sent is dropped on the way through the type.
        assert_eq!(serde_json::to_value(&error).unwrap(), body, "{name}");
    }
    let before: RunError = serde_json::from_slice(&broca("before.json")).unwrap();
    assert_eq!(before.provider_code, "request_too_large");
    assert_eq!(before.detail, None);
    let after: RunError = serde_json::from_slice(&broca("after.json")).unwrap();
    assert_eq!(after.provider_code, "media_limit_exceeded");
    assert_eq!(
        after.provider_detail_code.as_deref(),
        Some("request_too_large")
    );
    assert_eq!(after.provider.as_deref(), Some("stub"));
    assert_eq!(after.detail, Some(json!({"limit": "request_bytes"})));
}

#[tokio::test(start_paused = true)]
async fn a_run_result_with_the_media_error_is_a_failed_run_that_is_not_retried() {
    // The sample is the `error` object alone. Put it into a recorded run
    // result, as the runner does, and read that with the reply reader.
    let mut result: Value = serde_json::from_slice(&sample(RUNNER, "pi-run-result.json")).unwrap();
    result["error"] = serde_json::from_slice(&broca("after.json")).unwrap();
    let envelope = serde_json::to_vec(&json!({ "result": result })).unwrap();
    let result: RunResult = read_reply(&envelope).unwrap();
    assert_eq!(result.state, states::ERROR);
    let error = child_wait_error(result, "broca").await;
    assert!(matches!(error, SummaryError::RunFailed(_)), "{error:?}");
    let read = error.run_policy_error().expect("failed run policy error");
    assert_eq!(read.provider_code, "media_limit_exceeded");
    assert_eq!(read.class, "permanent");
    assert_eq!(read.detail, Some(json!({"limit": "request_bytes"})));
    // A permanent failure never waits and tries the same request again.
    assert_eq!(error.retry_delay(0), None);
}
