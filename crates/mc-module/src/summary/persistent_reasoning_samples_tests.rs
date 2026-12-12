use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use cortexkit_role_llm_runner::wire::read_reply;
use sha2::{Digest, Sha256};

use super::{attempt_on, states, AwaitParty, RunResult, RunStatus, Runner, SummaryError};

const API_STATUS: &str = "api_deadline.run_status.json";
const CHATGPT_STATUS: &str = "chatgpt.run_status.json";

fn corpus() -> Option<PathBuf> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../corpus-readonly/broca-persistent-reasoning-v1");
    match std::fs::metadata(&path) {
        Ok(metadata) => {
            assert!(metadata.is_dir(), "{} is not a directory", path.display());
            Some(path)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            eprintln!("skipping: shared corpus absent at {}", path.display());
            None
        }
        Err(error) => panic!("{}: {error}", path.display()),
    }
}

fn sample(dir: &Path, name: &str) -> Vec<u8> {
    let path = dir.join(name);
    std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn status(dir: &Path, name: &str) -> RunStatus {
    read_reply(&sample(dir, name)).unwrap_or_else(|error| panic!("{name}: {error:?}"))
}

#[test]
fn shared_samples_match_the_pinned_manifest() {
    let Some(dir) = corpus() else { return };
    let sums = sample(&dir, "SHA256SUMS");
    assert_eq!(
        sha256(&sums),
        "eb34890187770246fa658e29a72cd5e584e7ce0e899f43b999b61f4bc61c6b17"
    );
    for line in std::str::from_utf8(&sums).unwrap().lines() {
        let (expected, name) = line.split_once("  ").expect("`sum  name` line");
        assert_eq!(sha256(&sample(&dir, name)), expected, "{name}");
    }
}

#[test]
fn api_run_status_reads_the_permanent_reasoning_deadline() {
    let Some(dir) = corpus() else { return };
    let status = status(&dir, API_STATUS);
    assert_eq!(status.state, states::ERROR);
    assert_eq!(status.awaits.unwrap().party, AwaitParty::Nobody);
    let error = status.error.unwrap();
    assert_eq!(error.class, "permanent");
    assert_eq!(error.provider_code, "reasoning_deadline");
    assert_eq!(status.usage.unwrap().steps, 2);
}

#[test]
fn chatgpt_run_status_reads_the_completed_clock_run() {
    let Some(dir) = corpus() else { return };
    let status = status(&dir, CHATGPT_STATUS);
    assert_eq!(status.state, states::COMPLETED);
    assert!(status.error.is_none());
    assert!(status.awaits.is_none());
    assert_eq!(status.usage.unwrap().steps, 2);
}

#[tokio::test(start_paused = true)]
async fn summarizer_does_not_retry_the_permanent_reasoning_deadline() {
    let Some(dir) = corpus() else { return };
    let status = status(&dir, API_STATUS);
    let message = status.error.as_ref().unwrap().message.clone();

    // The sample is a status reply, not a result reply. Pass its decoded
    // terminal facts to the summarizer without claiming to decode a result.
    let mut result = RunResult::new("r1", status.state);
    result.awaits = status.awaits;
    result.error = status.error;
    result.usage = status.usage;
    let client = Runner::ended(result);

    let error = attempt_on(&client, tokio::time::Instant::now() + super::RUN_TIMEOUT)
        .await
        .expect_err("the summarizer must stop on the permanent error");
    assert!(matches!(error, SummaryError::Failed(detail) if detail.contains(&message)));
    assert_eq!(*client.sends.lock().unwrap(), 1);
    assert_eq!(*client.reads.lock().unwrap(), 1);
    assert_eq!(*client.cancelled.lock().unwrap(), 0);
}
