use super::*;

const CAPTURES: &str = concat!(
    env!("MC_MODULE_MANIFEST_DIR"),
    "/testdata/broca-run-errors-1129"
);

fn recorded(name: &str) -> Vec<u8> {
    std::fs::read(format!("{CAPTURES}/{name}")).unwrap_or_else(|error| panic!("{name}: {error}"))
}

#[test]
fn structured_retry_captures_match_their_hashes() {
    use sha2::{Digest, Sha256};

    let sums = std::fs::read_to_string(format!("{CAPTURES}/SHA256SUMS")).unwrap();
    let mut files = std::fs::read_dir(CAPTURES)
        .unwrap()
        .map(|file| file.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".json"))
        .collect::<Vec<_>>();
    files.sort();
    assert_eq!(files.len(), 8);
    let actual: String = files
        .iter()
        .map(|name| format!("{:x}  {name}\n", Sha256::digest(recorded(name))))
        .collect();
    assert_eq!(actual, sums);
}

fn refusal(
    decode: fn(&[u8]) -> ClientError,
    code: &str,
    message: &str,
    detail: serde_json::Value,
) -> ClientError {
    decode(
        &serde_json::to_vec(&json!({"code": code, "message": message, "detail": detail})).unwrap(),
    )
}

async fn refused_send(
    refused: ClientError,
) -> (Result<TaskReply, TaskError>, Vec<String>, Duration) {
    let started = tokio::time::Instant::now();
    let client = Client::new(&["p/a"], &[Ends::Reply("ok")]);
    client.send_errors.lock().unwrap().push_back(refused);
    let result = run(&client, &job(), &Task { fits: true }).await;
    (result, client.children(), started.elapsed())
}

pub async fn permanent_send_ignores_retry_words(decode: fn(&[u8]) -> ClientError) {
    let (result, children, _) = refused_send(refusal(
        decode,
        "open_failed",
        "The previous request said timeout and 429.",
        json!({"class": "permanent"}),
    ))
    .await;
    assert_eq!(children, ["mc-dream:17:0.0"]);
    assert!(result.unwrap_err().to_string().contains("timeout and 429"));
}

pub async fn a_nightly_task_goes_on_with_the_next_model_when_one_cannot_be_used(
    decode: fn(&[u8]) -> ClientError,
) {
    for refused in [
        &include_bytes!(
            "../../../mc-module/testdata/broca-model-refused-v1/provider_not_signed_in.session.send.reply.json"
        )[..],
        &include_bytes!(
            "../../../mc-module/testdata/broca-model-refused-v1/model_unknown.session.send.reply.json"
        )[..],
    ] {
        let started = tokio::time::Instant::now();
        let client = Client::new(&["p/a", "p/b"], &[Ends::Reply("ok")]);
        client
            .send_errors
            .lock()
            .unwrap()
            .push_back(decode(refused));
        let reply = run(&client, &job(), &Task { fits: true }).await.unwrap();
        assert_eq!(reply.text, "ok");
        assert_eq!(client.children().len(), 2);
        assert_eq!(started.elapsed(), Duration::ZERO); // timing-ok: the joined test starts Tokio paused.
    }
}

pub async fn transient_send_with_plain_text_retries(decode: fn(&[u8]) -> ClientError) {
    let (result, children, _) =
        refused_send(decode(&recorded("routing_unavailable.unreachable.json"))).await;
    assert_eq!(result.unwrap().text, "ok");
    assert_eq!(children, ["mc-dream:17:0.0", "mc-dream:17:0.1"]);
}

/// Refused as passing each time, the send says nothing about the model: the
/// run waits and goes on later, instead of ending with its batches unsent.
pub async fn a_send_that_stays_transient_waits_instead_of_failing_the_model(
    decode: fn(&[u8]) -> ClientError,
) {
    let client = Client::new(&["p/a"], &[Ends::Reply("ok")]);
    for _ in 0..3 {
        client.send_errors.lock().unwrap().push_back(refusal(
            decode,
            "routing_unavailable",
            "No account decision in time.",
            json!({"class": "transient", "retry_after_secs": 30}),
        ));
    }
    let result = run(&client, &job(), &Task { fits: true }).await;
    assert_eq!(client.children().len(), 3);
    match result.unwrap_err() {
        TaskError::AccountWait { wait, .. } => {
            assert_eq!(wait.code, "routing_unavailable");
            assert!(wait.until_ms - wait.at_ms >= 30_000);
        }
        other => panic!("expected a wait: {other}"),
    }
}

pub async fn permanent_saved_head_authentication_is_not_retried(decode: fn(&[u8]) -> ClientError) {
    for message in [
        "open failed: head publication: Head(Authentication)",
        "The saved head could not be authenticated.",
    ] {
        let (result, children, _) = refused_send(refusal(
            decode,
            "open_failed",
            message,
            json!({"class": "permanent"}),
        ))
        .await;
        assert_eq!(children, ["mc-dream:17:0.0"]);
        assert!(result.unwrap_err().to_string().contains(message));
    }
}

pub async fn classless_or_unknown_send_does_not_retry_on_words(decode: fn(&[u8]) -> ClientError) {
    for detail in [json!(null), json!({"class": "unknown"})] {
        let (result, children, _) =
            refused_send(refusal(decode, "open_failed", "503 overloaded", detail)).await;
        assert_eq!(children, ["mc-dream:17:0.0"]);
        assert!(result.is_err());
    }
}

pub async fn transient_send_code_keeps_backoff_for_a_short_hint(decode: fn(&[u8]) -> ClientError) {
    let (result, children, elapsed) = refused_send(refusal(
        decode,
        "transient",
        "Try the request again.",
        json!({"retry_after_secs": 1.25}),
    ))
    .await;
    assert!(result.is_ok());
    assert_eq!(children.len(), 2);
    assert!((Duration::from_secs(2)..=Duration::from_secs(3)).contains(&elapsed));
}

pub async fn transient_send_honors_a_longer_hint(decode: fn(&[u8]) -> ClientError) {
    for (detail, seconds) in [
        (json!({"retry_after_secs": 10.5, "retry_after_s": 10}), 10.5),
        (json!({"retry_after_s": 30}), 30.0),
    ] {
        let (result, children, elapsed) = refused_send(refusal(
            decode,
            "transient",
            "Try the request again.",
            detail,
        ))
        .await;
        assert!(result.is_ok());
        assert_eq!(children.len(), 2);
        assert_eq!(elapsed, Duration::from_secs_f64(seconds));
    }
}

pub async fn transient_send_does_not_retry_above_thirty_seconds(decode: fn(&[u8]) -> ClientError) {
    let (result, children, elapsed) = refused_send(refusal(
        decode,
        "transient",
        "Try the request again.",
        json!({"retry_after_secs": 30.5}),
    ))
    .await;
    assert!(result.is_err());
    assert_eq!(children.len(), 1);
    assert_eq!(elapsed, Duration::ZERO);
}

fn status_as_result(status: RunStatus) -> RunResult {
    let mut result = RunResult::new("run", status.state);
    result.error = status.error;
    result.reason = status.reason.map(String::from);
    result.usage = status.usage;
    result
}

async fn ended_run(ended: RunResult) -> (Result<TaskReply, TaskError>, usize, Duration) {
    let started = tokio::time::Instant::now();
    let client = Client::new(
        &["p/a"],
        &[Ends::Result(Box::new(ended)), Ends::Reply("ok")],
    );
    let result = run(&client, &job(), &Task { fits: true }).await;
    (result, client.children().len(), started.elapsed())
}

fn request_specific(error: TaskError) -> bool {
    match error {
        TaskError::Failed {
            request_specific, ..
        } => request_specific,
        other => panic!("expected a failed task: {other}"),
    }
}

#[tokio::test(start_paused = true)]
async fn broca_request_invalid_defers_that_request() {
    let status =
        serde_json::from_slice(&recorded("run_status.request_invalid_openai.json")).unwrap();
    let (result, sends, _) = ended_run(status_as_result(status)).await;
    assert_eq!(sends, 1);
    assert!(request_specific(result.unwrap_err()));
}

#[tokio::test(start_paused = true)]
async fn broca_context_overflow_defers_that_request() {
    let status =
        serde_json::from_slice(&recorded("run_status.context_overflow_anthropic.json")).unwrap();
    let (result, sends, _) = ended_run(status_as_result(status)).await;
    assert_eq!(sends, 1);
    assert!(request_specific(result.unwrap_err()));
}

#[tokio::test(start_paused = true)]
async fn thalamus_context_overflow_defers_that_request() {
    let status = serde_json::from_slice(include_bytes!(
        "../../../mc-module/testdata/length-refusal-v1/03-context-overflow-run-status.json"
    ))
    .unwrap();
    let (result, sends, _) = ended_run(status_as_result(status)).await;
    assert_eq!(sends, 1);
    assert!(request_specific(result.unwrap_err()));
}

#[tokio::test(start_paused = true)]
async fn context_overflow_class_defers_even_without_a_matching_code() {
    let result = RunResult::new("run", states::ERROR).with_error(RunError::new(
        "context_overflow",
        "The prompt did not fit.",
        "some_new_provider_code",
    ));
    let (result, sends, _) = ended_run(result).await;
    assert_eq!(sends, 1);
    assert!(request_specific(result.unwrap_err()));
}

#[tokio::test(start_paused = true)]
async fn structured_billing_rate_limit_and_crash_are_not_request_refusals() {
    for name in [
        "run_status.billing_exhausted_anthropic_apikey.json",
        "run_status.transient_rate_limited_credential.json",
        "run_status.runner_crash.json",
        "run_result.runner_crash.json",
    ] {
        let mut ended = if name.starts_with("run_status.") {
            status_as_result(serde_json::from_slice(&recorded(name)).unwrap())
        } else {
            serde_json::from_slice(&recorded(name)).unwrap()
        };
        if name.contains("rate_limited") {
            // Make the runner exhaust its retry budget using this same error.
            let ended = Ends::Result(Box::new(ended));
            let client = Client::new(&["p/a"], &[ended.clone(), ended.clone(), ended]);
            let result = run(&client, &job(), &Task { fits: true }).await;
            assert_eq!(client.children().len(), 1 + MAX_RETRIES);
            assert!(!request_specific(result.unwrap_err()), "{name}");
            continue;
        }
        ended.run_id = "run".into();
        let (result, sends, _) = ended_run(ended).await;
        assert_eq!(sends, 1, "{name}");
        assert!(!request_specific(result.unwrap_err()), "{name}");
    }
}

#[tokio::test(start_paused = true)]
async fn auth_required_class_is_not_retryable() {
    // The paused capture predates today's RunUsage shape. Decode its error
    // with the pinned RunError type and exercise it on a terminal result.
    let mut body: serde_json::Value =
        serde_json::from_slice(&recorded("run_status.paused_auth_routed.json")).unwrap();
    let recorded: RunError = serde_json::from_value(body["error"].take()).unwrap();
    let mut misleading = recorded.clone();
    misleading.message = "503 overloaded".into();
    for error in [recorded, misleading] {
        let ended = RunResult::new("run", states::ERROR).with_error(error);
        let (result, sends, _) = ended_run(ended).await;
        assert_eq!(sends, 1);
        assert!(!request_specific(result.unwrap_err()));
    }
}

#[tokio::test(start_paused = true)]
async fn permanent_run_error_ignores_rate_limit_words() {
    let ended = RunResult::new("run", states::ERROR).with_error(RunError::new(
        "permanent",
        "The response describes a rate limit.",
        "provider_error",
    ));
    let (result, sends, _) = ended_run(ended).await;
    assert_eq!(sends, 1);
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("describes a rate limit"));
}

#[tokio::test(start_paused = true)]
async fn unknown_run_error_class_ignores_retry_words() {
    for message in ["503 overloaded", "overloaded"] {
        let client = Client::new(&["p/a"], &[Ends::Error(message), Ends::Reply("ok")]);
        let result = run(&client, &job(), &Task { fits: true }).await;
        assert_eq!(client.children().len(), 1);
        assert!(!request_specific(result.unwrap_err()));
    }
}

#[tokio::test(start_paused = true)]
async fn unknown_provider_code_ignores_legacy_request_prefix() {
    let client = Client::new(
        &["p/a"],
        &[Ends::Error("invalid_request_error: the prompt is too long")],
    );
    let result = run(&client, &job(), &Task { fits: true }).await;
    assert_eq!(client.children().len(), 1);
    assert!(!request_specific(result.unwrap_err()));
}

#[tokio::test(start_paused = true)]
async fn transient_run_error_honors_a_longer_hint_without_keywords() {
    let ended = RunResult::new("run", states::ERROR).with_error(
        RunError::new("transient", "Please try again.", "provider_error")
            .with_retry_after_secs(12.0),
    );
    let (result, sends, elapsed) = ended_run(ended).await;
    assert_eq!(result.unwrap().text, "ok");
    assert_eq!(sends, 2);
    assert_eq!(elapsed, Duration::from_secs(12));
}

#[tokio::test(start_paused = true)]
async fn transient_run_error_does_not_retry_above_thirty_seconds() {
    let ended = RunResult::new("run", states::ERROR).with_error(
        RunError::new("transient", "503 overloaded", "provider_error").with_retry_after_secs(31.0),
    );
    let (result, sends, elapsed) = ended_run(ended).await;
    assert_eq!(sends, 1);
    assert_eq!(elapsed, Duration::ZERO);
    assert!(!request_specific(result.unwrap_err()));
}
