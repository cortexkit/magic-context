//! Recorded runner replies for a run cut by a restart.

use super::*;
use cortexkit_role_llm_runner::run::{RunCancelReply, RunReason};
use cortexkit_role_llm_runner::send_status::SendStatusReply;
use cortexkit_role_llm_runner::{ops, wire::read_reply};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::future::{poll_fn, Future};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::Poll;
use tokio::time::Instant;

const RUN: &str = "r1";
const SEND: &str = "k1";
const AGENT_RUN: &str = "run_ebc33af3a80a08ea639ffdf1";
const AGENT_SEND: &str = "repeated-send";
const WINDOW: Duration = Duration::from_secs(2);
const SEND_KINDS: [SendKind; 5] = [
    SendKind::TurnOne,
    SendKind::TurnTwo,
    SendKind::FactCheck,
    SendKind::Dream,
    SendKind::Bench,
];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/restart-resume-1201")
}

fn agent_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/resume-reply-v1")
}

fn read(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn decode<T: serde::de::DeserializeOwned>(path: &Path) -> T {
    // The recordings are operation answers; the runner's wire adds this envelope.
    let mut body = br#"{"result":"#.to_vec();
    body.extend(read(path));
    body.push(b'}');
    read_reply(&body).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn reply<T: serde::de::DeserializeOwned>(name: &str) -> T {
    decode(&root().join(name))
}

#[test]
fn broca_recordings_match_their_published_sums() {
    let root = root();
    let files: BTreeSet<_> = std::fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".json"))
        .collect();
    let sums = std::fs::read_to_string(root.join("SHA256SUMS")).unwrap();
    assert_eq!(check_sums(&root, &sums), files);
    assert_eq!(files.len(), 14);
}

#[test]
fn agent_runner_recordings_match_their_published_sums() {
    let root = agent_root();
    let sums = std::fs::read_to_string(root.join("SHA256SUMS")).unwrap();
    assert_eq!(
        format!("{:x}", Sha256::digest(&sums)),
        "12a7b841bf2a2e341f2d8322fa599c8bb300519f18772b8129aebfbbcafe8b1f"
    );
    assert_eq!(
        check_sums(&root, &sums),
        BTreeSet::from([
            "README.md".into(),
            "session-send.json".into(),
            "run-status.json".into()
        ])
    );
}

fn check_sums(root: &Path, sums: &str) -> BTreeSet<String> {
    let mut listed = BTreeSet::new();
    for line in sums.lines() {
        let (expected, name) = line.split_once("  ").unwrap();
        assert!(listed.insert(name.to_owned()), "duplicate hash for {name}");
        assert_eq!(
            format!("{:x}", Sha256::digest(read(&root.join(name)))),
            expected,
            "{name}"
        );
    }
    listed
}

fn drain_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/drain-planless-cache-v1")
}

fn drain_reply<T: serde::de::DeserializeOwned>(name: &str) -> T {
    read_reply(&read(&drain_root().join(name))).unwrap_or_else(|error| panic!("{name}: {error:?}"))
}

const DRAIN_SUBMISSION: &str = "sub-run-sid-FTMmeqKCA4DB1j0WZLKFA4";
const DRAIN_RUN: &str = "run-sid-FTMmeqKCA4DB1j0WZLKFA4";

#[test]
fn broca_drain_send_recordings_match_their_published_sums() {
    let root = drain_root();
    let sums = std::fs::read_to_string(root.join("SHA256SUMS")).unwrap();
    assert_eq!(
        format!("{:x}", Sha256::digest(&sums)),
        "19f0c6f07de5f3e6ca61c8c120000830bca2aed2afa8a5806a7fbc36ccec504e"
    );
    assert_eq!(
        check_sums(&root, &sums),
        BTreeSet::from([
            "first-send.json".into(),
            "retry.json".into(),
            "send-status.json".into()
        ])
    );
}

#[test]
fn broca_drain_send_recordings_decode_as_pending_pending_finished() {
    for file in ["first-send.json", "retry.json"] {
        let reply: SendReply = drain_reply(file);
        assert_eq!(reply.state, send_states::PENDING, "{file}");
        assert_eq!(
            reply.submission_id.as_deref(),
            Some(DRAIN_SUBMISSION),
            "{file}"
        );
        assert!(reply.run_id.is_none(), "{file}");
    }
    let reply: SendStatusReply = drain_reply("send-status.json");
    assert_eq!(reply.state, send_states::FINISHED);
    assert_eq!(reply.run_id.as_deref(), Some(DRAIN_RUN));
    assert_eq!(reply.reason.as_deref(), Some("completed"));
    assert!(reply.baseline.is_some());
}

#[tokio::test(start_paused = true)]
async fn broca_drain_send_summary_follows_finished_retry_on_the_original_send() {
    let mut result = RunResult::new(DRAIN_RUN, states::COMPLETED);
    result.final_message = Some(cortexkit_role_llm_runner::run::FinalMessage {
        ordinal: 1,
        mid: "answer".into(),
        text: "summary answer".into(),
    });
    let client = Runner {
        cache_policy: true,
        ..Runner::ended(result)
    };
    // The send and send-status operations use the same reply type.
    // The summary loop replays the send; the last capture supplies its reply.
    client.send_answers.lock().unwrap().extend(
        ["first-send.json", "retry.json", "send-status.json"]
            .map(|name| Ok(drain_reply::<SendReply>(name))),
    );
    let start = Instant::now();
    let (result, _, observed) = follow(&client, SendKind::TurnOne, start + WINDOW, SEND).await;
    let (reply, run_id) = result.unwrap().completed_with_id().unwrap();
    assert_eq!(run_id, DRAIN_RUN);
    assert_eq!(reply.text, "summary answer");
    assert!(start.elapsed() < WINDOW);
    assert_eq!(*client.sent_ids.lock().unwrap(), [SEND; 3]);
    let bodies = client.sent_bodies.lock().unwrap();
    let original: Value = serde_json::from_slice(&bodies[0]).unwrap();
    assert!(original["cache"].is_object() && original.get("plan").is_none());
    assert!(bodies.iter().all(|body| body == &bodies[0]));
    assert_eq!(*client.polled_ids.lock().unwrap(), [DRAIN_RUN]);
    assert!(observed.accepted && observed.finished && !observed.never_delivered);
    assert!(client.status_ids.lock().unwrap().is_empty());
    assert!(client.withdrawn.lock().unwrap().is_empty());
    assert_no_cancel(&client, SendKind::TurnOne);
}

fn paused_send(path: &Path, run_id: &str) -> SendReply {
    let send: SendReply = decode(path);
    assert_eq!(send.state, send_states::PAUSED);
    assert_eq!(send.run_id.as_deref(), Some(run_id));
    assert_eq!(send.pause_reason.as_deref(), Some("restart"));
    assert!(send.reason.is_none());
    send
}

fn restart_status(path: &Path) -> RunStatus {
    let status: RunStatus = decode(path);
    assert_eq!(status.state, states::PAUSED);
    assert_eq!(status.reason, Some(RunReason::Restart));
    let awaits = status.awaits.as_ref().expect("restart wait has an owner");
    assert_eq!(awaits.party, AwaitParty::Runner);
    assert_eq!(awaits.reason, Some(RunReason::Restart));
    assert_eq!(status.usage.as_ref().unwrap().steps, 0);
    status
}

fn paused_result(case: &str) -> RunResult {
    let result: RunResult = reply(&format!("{case}.run_result.json"));
    assert_eq!(result.state, states::PAUSED);
    assert_eq!(result.run_id, RUN);
    assert_eq!(result.reason.as_deref(), Some("restart"));
    assert!(
        result.awaits.is_none(),
        "only status carries the wait owner"
    );
    assert_eq!(result.usage.as_ref().unwrap().steps, 0);
    result
}

fn runner(case: &str, status: RunStatus) -> Runner {
    runner_with(broca_send(), status, paused_result(case))
}

fn broca_send() -> SendReply {
    let send = paused_send(&root().join("02-paused.session_send_retry.json"), RUN);
    assert!(send.delivered.is_none());
    send
}

fn runner_with(send: SendReply, status: RunStatus, result: RunResult) -> Runner {
    let client = Runner {
        status: Some(status),
        ..Runner::ended(result)
    };
    client.send_answers.lock().unwrap().push_back(Ok(send));
    client
}

async fn follow(
    client: &Runner,
    kind: SendKind,
    deadline: Instant,
    send_id: &str,
) -> (Result<Ended, SummaryError>, Option<StepUsage>, ObservedSend) {
    let model = ModelRef::new("test", "model");
    let how = Model {
        model: &model,
        decision_id: "decision",
        output_tokens: 1000,
        system: "system",
        deadline,
        continuation: matches!(kind, SendKind::TurnTwo | SendKind::FactCheck),
        creates_child: kind != SendKind::TurnTwo,
        attribution: None,
        keep_child: false,
        cache_ttl: cortexkit_role_llm_runner::cache::Ttl::Short,
        plan: None,
        send: kind,
    };
    let mut usage = None;
    let mut observed = ObservedSend::default();
    let ended = send_and_wait_recorded(
        client,
        &child(),
        send_id,
        "prompt",
        &how,
        &mut usage,
        &mut observed,
    )
    .await;
    (ended, usage, observed)
}

async fn assert_pending<F: Future>(mut waiting: Pin<&mut F>, kind: SendKind) {
    poll_fn(|cx| {
        assert!(
            waiting.as_mut().poll(cx).is_pending(),
            "{kind:?}: before deadline"
        );
        Poll::Ready(())
    })
    .await;
}

fn followed(client: &Runner, kind: SendKind, send_id: &str, run_id: &str) {
    assert_eq!(
        *client.sent_ids.lock().unwrap(),
        [send_id],
        "{kind:?}: only the original send ID"
    );
    let results = client.polled_ids.lock().unwrap();
    assert!(!results.is_empty(), "{kind:?}: followed the run");
    assert!(
        results.iter().all(|id| id == run_id),
        "{kind:?}: result reads {results:?}"
    );
    let statuses = client.status_ids.lock().unwrap();
    assert!(
        statuses.iter().all(|id| id.as_deref() == Some(run_id)),
        "{kind:?}: status reads {statuses:?}"
    );
}

fn error_of(result: Result<Ended, SummaryError>) -> SummaryError {
    result.err().expect("unexpected reply")
}

fn assert_no_cancel(client: &Runner, kind: SendKind) {
    let cancels = client.cancel_calls.lock().unwrap();
    assert!(
        cancels.is_empty(),
        "{kind:?}: unexpected cancellation {cancels:?}"
    );
}

fn assert_deadline_cancel(client: &Runner, kind: SendKind, deadline: Instant, run_id: &str) {
    assert_eq!(*client.status_ids.lock().unwrap(), [Some(run_id.into())]);
    assert_eq!(
        *client.cancel_calls.lock().unwrap(),
        [(run_id.into(), deadline)],
        "{kind:?}: only cancel the named run at the deadline"
    );
}

#[tokio::test(start_paused = true)]
async fn paused_resends_follow_named_runs_with_or_without_delivery_receipts() {
    let agent_send = paused_send(&agent_root().join("session-send.json"), AGENT_RUN);
    let receipt = agent_send.delivered.as_ref().unwrap();
    assert_eq!(receipt.r#as, "turn");
    assert_eq!(receipt.r#ref.as_deref(), Some(AGENT_RUN));
    assert!(agent_send.baseline.is_some());
    let agent_status = restart_status(&agent_root().join("run-status.json"));
    // Agent Runner captured no run.result. Use its recorded status and a
    // matching nonterminal result so both sends exercise the same wait.
    let mut agent_result = RunResult::new(AGENT_RUN, states::PAUSED);
    agent_result.reason = Some("restart".into());
    agent_result.usage.clone_from(&agent_status.usage);
    let cases = [
        (
            SEND,
            RUN,
            broca_send(),
            restart_status(&root().join("01-paused.run_status.json")),
            paused_result("01-paused"),
        ),
        (
            AGENT_SEND,
            AGENT_RUN,
            agent_send,
            agent_status,
            agent_result,
        ),
    ];
    let ack: RunCancelReply = reply("04-cancel.run_cancel.json");
    assert!(matches!(ack, RunCancelReply::Ack));
    for (send_id, run_id, send, status, paused) in cases {
        for kind in SEND_KINDS {
            for cancels in [matches!(ack, RunCancelReply::Ack), false] {
                let client = Runner {
                    cancels,
                    ..runner_with(send.clone(), status.clone(), paused.clone())
                };
                let deadline = Instant::now() + WINDOW;
                let mut waiting = std::pin::pin!(follow(&client, kind, deadline, send_id));
                assert_pending(waiting.as_mut(), kind).await;
                tokio::time::advance(WINDOW - Duration::from_millis(1)).await;
                assert_pending(waiting.as_mut(), kind).await;
                followed(&client, kind, send_id, run_id);
                assert_no_cancel(&client, kind);

                let (result, usage, observed) = waiting.await;
                assert_eq!(
                    error_of(result),
                    if cancels {
                        SummaryError::Failed(TIMED_OUT.into())
                    } else {
                        SummaryError::Uncertain(TIMED_OUT.into())
                    }
                );
                assert_eq!(Instant::now(), deadline);
                followed(&client, kind, send_id, run_id);
                assert_deadline_cancel(&client, kind, deadline, run_id);
                assert!(usage.is_none());
                assert!(observed.accepted && !observed.finished && !observed.never_delivered);
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn broca_paused_resend_returns_the_resumed_reply_and_usage() {
    let status: RunStatus = reply("03-completed.run_status.json");
    let completed: RunResult = reply("03-completed.run_result.json");
    assert_eq!(status.state, states::COMPLETED);
    assert_eq!(completed.state, states::COMPLETED);
    assert_eq!(status.usage, completed.usage);
    for kind in SEND_KINDS {
        let client = runner("01-paused", status.clone());
        client.results.lock().unwrap().push_back(completed.clone());
        let started = Instant::now();
        let (result, usage, observed) = follow(&client, kind, started + WINDOW, SEND).await;
        let (reply, run_id) = result.unwrap().completed_with_id().unwrap();
        assert_eq!(run_id, RUN);
        assert_eq!(reply.text, "the whole answer");
        assert_eq!(reply.steps, Some(1));
        assert!(!reply.length_capped);
        let usage = usage.unwrap();
        assert_eq!(
            (usage.prompt_tokens, usage.output_tokens),
            (Some(100), Some(20))
        );
        assert_eq!(
            (
                usage.cache_read_tokens,
                usage.cache_write_tokens,
                usage.reasoning_tokens
            ),
            (None, None, None)
        );
        let aggregate = observed.usage.unwrap();
        assert!(observed.finished && observed.terminal_usage);
        assert_eq!((aggregate.steps, aggregate.unreported_steps), (1, 0));
        assert_eq!(aggregate.by_model.len(), 1);
        let model = &aggregate.by_model[0];
        assert_eq!(
            (model.provider.as_str(), model.model.as_str()),
            ("stub", "m")
        );
        assert_eq!(
            (
                model.steps,
                model.unreported_steps,
                model.input_tokens,
                model.output_tokens
            ),
            (1, 0, Some(100), Some(20))
        );
        assert!((started..started + WINDOW).contains(&Instant::now()));
        followed(&client, kind, SEND, RUN);
        assert_eq!(*client.polled_ids.lock().unwrap(), [RUN, RUN]);
        assert!(client.status_ids.lock().unwrap().is_empty());
        assert_no_cancel(&client, kind);
    }
}

#[tokio::test(start_paused = true)]
async fn broca_cancelled_status_prevents_another_cancel_but_does_not_replace_the_result() {
    let status: RunStatus = reply("04-cancel.run_status.json");
    assert_eq!(status.state, states::CANCELLED);
    assert!(status.error.is_none() && status.awaits.is_none());
    for kind in SEND_KINDS {
        for terminal_result in [false, true] {
            let client = runner("01-paused", status.clone());
            if terminal_result {
                // Only status was recorded. Compare it with what a terminal
                // result would do, without treating that result as a capture.
                client
                    .results
                    .lock()
                    .unwrap()
                    .push_back(RunResult::new(RUN, states::CANCELLED));
            }
            let deadline = Instant::now() + WINDOW;
            let (result, usage, _) = follow(&client, kind, deadline, SEND).await;
            let error = error_of(result);
            if terminal_result {
                assert!(
                    matches!(&error, SummaryError::RunFailed(failure) if failure.state == states::CANCELLED)
                );
                assert_eq!(
                    error.to_string(),
                    "the run ended cancelled: no reason given"
                );
                assert!(Instant::now() < deadline);
                assert!(client.status_ids.lock().unwrap().is_empty());
            } else {
                assert_eq!(error, SummaryError::Failed(TIMED_OUT.into()));
                assert_eq!(Instant::now(), deadline);
                assert_eq!(*client.status_ids.lock().unwrap(), [Some(RUN.into())]);
            }
            assert_eq!(
                Failure::from(error).routing_outcome(usage.is_some()),
                Outcome::Failed
            );
            followed(&client, kind, SEND, RUN);
            assert_no_cancel(&client, kind);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn broca_crash_orphan_recovers_as_a_restart_pause() {
    let status = restart_status(&root().join("05-crash-orphan.run_status.json"));
    for kind in SEND_KINDS {
        let client = runner("05-crash-orphan", status.clone());
        let deadline = Instant::now() + WINDOW;
        let (result, usage, _) = follow(&client, kind, deadline, SEND).await;
        assert_eq!(error_of(result), SummaryError::Failed(TIMED_OUT.into()));
        assert_eq!(Instant::now(), deadline);
        assert!(usage.is_none());
        followed(&client, kind, SEND, RUN);
        assert_deadline_cancel(&client, kind, deadline, RUN);
    }
}

fn stored_read_refusal(method: &str) -> ClientError {
    let projection: Value = serde_json::from_slice(&read(
        &root().join("05-crash-orphan.stored-read-refusal.json"),
    ))
    .unwrap();
    assert_eq!(projection["serve_error"], "Open");
    assert_eq!(projection["class"], "transient");
    let message = projection["message"].as_str().unwrap();
    assert!(message.starts_with("run_end_unrecorded: "));
    // The sample is a serve error projection, not a wire frame. Only the
    // message and class were captured; the envelope's code is a stand-in.
    let body = json!({"code": "test_refusal", "message": message, "detail": {"class": projection["class"]}});
    let error = crate::transport::runner_refusal_from_wire_for_test(
        method,
        &serde_json::to_vec(&body).unwrap(),
    );
    assert_eq!(error.refusal_message.as_deref(), Some(message));
    assert_eq!(error.detail.as_ref().unwrap()["class"], "transient");
    error
}

#[tokio::test(start_paused = true)]
async fn broca_unrecorded_end_is_an_unknown_read_not_a_never_ran_send() {
    let result_refusal = stored_read_refusal(ops::RUN_RESULT);
    let status_refusal = stored_read_refusal(ops::RUN_STATUS);
    for kind in SEND_KINDS {
        let status = restart_status(&root().join("05-crash-orphan.run_status.json"));
        let client = Runner {
            result_refusal: Some(result_refusal.clone()),
            status_refusal: Some(status_refusal.clone()),
            cancels: false,
            ..runner("05-crash-orphan", status)
        };
        let deadline = Instant::now() + WINDOW;
        let mut waiting = std::pin::pin!(follow(&client, kind, deadline, SEND));
        assert_pending(waiting.as_mut(), kind).await;
        followed(&client, kind, SEND, RUN);
        assert_no_cancel(&client, kind);
        let (result, usage, observed) = waiting.await;
        assert_eq!(error_of(result), SummaryError::Uncertain(TIMED_OUT.into()));
        assert_eq!(Instant::now(), deadline);
        assert!(observed.accepted && !observed.finished && !observed.never_delivered);
        assert!(usage.is_none());
        assert!(
            client.polled_ids.lock().unwrap().len() > 1,
            "retry the read, not the send"
        );
        followed(&client, kind, SEND, RUN);
        assert_deadline_cancel(&client, kind, deadline, RUN);
    }
}

#[tokio::test(start_paused = true)]
async fn broca_restart_loop_is_a_provider_failure_without_a_same_route_retry() {
    let status: RunStatus = reply("06-restart-loop.run_status.json");
    let result: RunResult = reply("06-restart-loop.run_result.json");
    assert_eq!(status.state, states::INTERRUPTED);
    assert_eq!(
        status.reason,
        Some(RunReason::Unknown("restart_loop".into()))
    );
    let status_error = status.error.as_ref().unwrap();
    assert_eq!(status_error.class, "permanent");
    assert_eq!(status_error.provider_code, "restart_loop");
    assert!(
        result.error.is_none(),
        "the permanent error is only in status"
    );
    assert_eq!(result.state, states::INTERRUPTED);
    assert_eq!(result.reason.as_deref(), Some("restart_loop"));
    for kind in SEND_KINDS {
        let client = runner("01-paused", status.clone());
        client.results.lock().unwrap().push_back(result.clone());
        let deadline = Instant::now() + WINDOW;
        let (ended, usage, observed) = follow(&client, kind, deadline, SEND).await;
        let error = error_of(ended);
        assert!(
            matches!(&error, SummaryError::RunFailed(failure) if failure.state == states::INTERRUPTED)
        );
        assert_eq!(error.to_string(), "the run ended interrupted: restart_loop");
        assert_eq!(
            super::super::super::telemetry::summary_error_class(&error),
            "provider_error"
        );
        assert!(error.run_policy_error().is_none());
        assert!(error.retry_delay(0).is_none());
        assert_eq!(observed.error_class, None);
        assert_eq!(
            Failure::from(error).routing_outcome(usage.is_some()),
            Outcome::Failed
        );
        assert!(Instant::now() < deadline);
        followed(&client, kind, SEND, RUN);
        assert!(client.status_ids.lock().unwrap().is_empty());
        assert_no_cancel(&client, kind);
    }

    // A first turn may try a different model after it reports the route
    // failed. Prove it does not retry the same route first.
    let client = Runner::ended(result);
    let failure = run(&client, None, &account_wait_send_tests::job())
        .await
        .err()
        .unwrap();
    assert!(
        matches!(failure, SummaryError::Failed(message) if message.contains("interrupted: restart_loop"))
    );
    assert_eq!(*client.sends.lock().unwrap(), 1 + MAX_FALLBACKS);
    assert_eq!(*client.selects.lock().unwrap(), 1 + MAX_FALLBACKS);
    assert_eq!(
        *client.reports.lock().unwrap(),
        vec![Outcome::Failed; 1 + MAX_FALLBACKS]
    );
}
