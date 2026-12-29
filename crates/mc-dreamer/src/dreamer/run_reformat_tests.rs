//! A code-reading run whose completed reply its task can't use is asked
//! once, in the same child and for one step, for the answer in the task's
//! format; the task's own message for that is pinned here.

use super::*;

/// The format [`FormattedTask`] restates.
const FORMAT: &str = "Reply with only ok.";

/// A task that accepts only `"ok"`, as [`Task`] does, and restates its
/// format when a code-reading reply can't be used.
struct FormattedTask;

impl TaskInput for FormattedTask {
    fn system(&self) -> &str {
        "You keep the docs."
    }
    fn prompt(&self, _: Window, _: u64) -> Option<String> {
        Some("the change".into())
    }
    fn accepts(&self, reply: &str) -> Result<(), String> {
        Task { fits: true }.accepts(reply)
    }
    fn reformat(&self) -> Option<&'static str> {
        Some(FORMAT)
    }
}

/// A run of the docs-upkeep task's kind, which reads code without a step cap.
fn docs() -> TaskRun<'static> {
    TaskRun {
        demand: DREAM_DEMANDS
            .iter()
            .find(|demand| demand.kind == "maintain-docs")
            .unwrap(),
        ..verify()
    }
}

#[test]
fn each_code_reading_task_restates_its_own_answer_format() {
    use crate::dreamer::tasks::{maintain_docs, map_memories, refresh_primers, verify};
    assert_eq!(
        reformat_message("the reply holds no JSON array of section changes", maintain_docs::REFORMAT),
        "Your last message can't be read as your answer: the reply holds no JSON array of section changes. Don't read anything more. Reply with only the JSON array of section changes, `[]` when nothing changes, and nothing else."
    );
    assert_eq!(
        refresh_primers::REFORMAT,
        r#"Reply with only the JSON object `{"answer": "..."}`, `{"answer": ""}` when you could not find the code, and nothing else."#
    );
    assert_eq!(
        verify::REFORMAT,
        "Reply with only one complete `<verify>` XML manifest, with a verdict for every memory, and nothing else."
    );
    assert_eq!(
        map_memories::REFORMAT,
        "Reply with only one complete `<mappings>` XML manifest covering every memory you decided, and nothing else."
    );
}

/// The child that answered in prose is asked once for the answer alone, in
/// the same conversation and for one step; that answer is the run's, and no
/// other model is tried.
#[tokio::test(start_paused = true)]
async fn a_completed_reply_without_the_answer_is_asked_for_once_more_in_the_same_child() {
    let client = reading_client(
        &["p/a", "p/b"],
        &[
            Ends::Spent("Both documents are still right.", 400),
            Ends::Spent("ok", 50),
        ],
    );
    let reply = run(&client, &docs(), &FormattedTask).await.unwrap();
    assert_eq!(reply.text, "ok");
    assert_eq!(reply.child, "mc-dream:18:0.0");
    assert_eq!(reply.steps, Some(2));
    assert_eq!(reply.usage.unwrap().prompt_tokens, Some(450));
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 2);
    let (child, again) = &sends[1];
    assert_eq!(child.session.session, "mc-dream:18:0.0");
    assert_eq!(
        again.prompt.as_deref(),
        Some(
            "Your last message can't be read as your answer: not ok: Both documents are still right.. Don't read anything more. Reply with only ok."
        )
    );
    assert_eq!(again.send_id, "mc-dream:18:0.0:reformat");
    assert_eq!(again.runner_params["stop_when"], json!({"max_steps": 1}));
    assert!(again.plan.is_none());
    drop(sends);
    assert_eq!(client.selects.lock().unwrap().len(), 1);
    // Each send's usage is reported to the one decision, as finalize's is.
    assert_eq!(*client.reports.lock().unwrap(), ["decision-a completed"; 2]);
}

/// When the answer to the format request can't be used either, the model
/// fails as before, after that one request, and the error quotes the start
/// of both replies.
#[tokio::test(start_paused = true)]
async fn a_second_unusable_reply_fails_the_model_quoting_both_replies() {
    let long = format!("{}TAIL", "x".repeat(REPLY_HEAD_CHARS));
    let client = reading_client(
        &["p/a"],
        &[
            Ends::Result(Box::new(completed(
                &format!("First \"prose\"\n{long}"),
                None,
            ))),
            Ends::Reply("still prose"),
        ],
    );
    let error = run(&client, &docs(), &FormattedTask).await.unwrap_err();
    let TaskError::Failed {
        error,
        unusable_reply: true,
        ..
    } = error
    else {
        panic!("{error:?}");
    };
    let first_head: String = format!("First \"prose\"\n{long}")
        .chars()
        .take(REPLY_HEAD_CHARS)
        .collect();
    assert_eq!(
        error,
        format!(
            "the reply can't be used: not ok: First \"prose\"\n{long} (child mc-dream:18:0.0); asked once more for the answer alone, it still can't be used: not ok: still prose; the first reply began {first_head:?}; the second began \"still prose\""
        )
    );
    assert!(!error.ends_with("TAIL\""));
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 2, "one format request, no more");
    assert_eq!(sends[1].1.send_id, "mc-dream:18:0.0:reformat");
}

#[tokio::test(start_paused = true)]
async fn a_lost_nightly_reformat_answer_fails_without_sending_the_batch_to_another_route() {
    let mut client = reading_client(&["p/a", "p/b"], &[Ends::Reply("prose"), Ends::Reply("ok")]);
    client.send_error_at = 2;
    client
        .send_errors
        .lock()
        .unwrap()
        .push_back(ClientError::refused(
            crate::client::OUTCOME_UNKNOWN,
            "the runner cannot recover the outcome",
        ));
    let error = run(&client, &docs(), &FormattedTask).await.unwrap_err();
    assert!(matches!(error, TaskError::Failed {
        error, unusable_reply: false, request_specific: false, ..
    } if error.contains("outcome_unknown")));
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 2);
    assert!(sends[1].1.send_id.ends_with(":reformat"));
    assert_eq!(sends[0].0.session, sends[1].0.session);
}

/// A reply to the format request that reads code again is no answer.
#[tokio::test(start_paused = true)]
async fn a_format_request_answered_with_another_read_fails_the_model() {
    let client = reading_client(&["p/a"], &[Ends::Reply("prose"), Ends::StepCapped(1)]);
    let error = run(&client, &docs(), &FormattedTask).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("it still can't be used: it asked for another read instead of answering"),
        "{error}"
    );
    assert_eq!(client.sends.lock().unwrap().len(), 2);
}

/// A task that reads no code is not asked again: its unusable reply moves
/// to the next model as it always did.
#[tokio::test(start_paused = true)]
async fn a_task_that_reads_no_code_is_not_asked_for_its_format() {
    let client = Client::new(&["p/a", "p/b"], &[Ends::Reply("prose"), Ends::Reply("ok")]);
    let reply = run(&client, &job(), &FormattedTask).await.unwrap();
    assert_eq!(reply.child, "mc-dream:17:1.0");
    assert_eq!(client.children(), ["mc-dream:17:0.0", "mc-dream:17:1.0"]);
}
