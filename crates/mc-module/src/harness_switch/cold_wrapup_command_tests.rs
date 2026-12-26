//! A person's "Summarize history" (the `wrapup` command) for a chat that is
//! not in memory. The preview answers from saved state alone (no worker, no
//! runner read); the run that follows brings the chat up with the reads
//! `wrapup.start` uses and then runs as for a chat in memory.

use super::wrapup_service_tests::cold_chat;
use super::*;
use cortexkit_role_user_commands as commands;

fn principal() -> subc_protocol::Principal {
    subc_protocol::Principal::Reserved {
        module_id: "occipital".into(),
    }
}

fn preview_request() -> commands::ModulePreviewRequest {
    commands::ModulePreviewRequest::new(
        "wrapup",
        commands::Subject::session(commands::SessionRef::new(
            "thalamus",
            "opencode2",
            "oc-synthetic",
        )),
        Default::default(),
        commands::Caller::new("desktop", "operator_app"),
    )
}

async fn preview(fixture: &Fixture) -> Result<commands::Preview, subc_protocol::ErrorBody> {
    let body =
        serde_json::to_vec(&json!({"method": "commands.preview", "params": preview_request()}))
            .unwrap();
    fixture
        .module
        .command_request(&principal(), &body)
        .await
        .map(|answer| serde_json::from_value(answer).unwrap())
}

fn run_body(version: &str, request_id: &str) -> Vec<u8> {
    let run = commands::ModuleRunRequest::new(preview_request(), version.to_owned(), request_id);
    serde_json::to_vec(&json!({"method": "commands.run", "params": run})).unwrap()
}

async fn run(fixture: &Fixture, version: &str, request_id: &str) -> Value {
    fixture
        .module
        .command_request(&principal(), &run_body(version, request_id))
        .await
        .unwrap()
}

fn cold_reads() -> usize {
    crate::module::COLD_PREVIEW_READS.load(Ordering::SeqCst)
}

fn saved_target(fixture: &Fixture) -> Option<crate::session::wrapup::Target> {
    crate::store::Store::open(&fixture.path("sessions.db"))
        .unwrap()
        .load(&source())
        .unwrap()
        .wrapup_target
}

/// Regression test: a chat not in memory with unsummarized history used to
/// be previewed as "not managed" (no Run offered), and its run answered
/// `not_managed`. Now the preview offers Run from saved state alone: two
/// store reads, no worker, no runner read, nothing left in memory, and a
/// second preview the same. The run with that preview's version brings the
/// chat up by reads and schedules; repeated, it answers the same.
#[tokio::test]
async fn a_cold_chats_summarize_history_is_offered_and_its_run_schedules() {
    let _serial = SERIAL.lock().await;
    let fixture = cold_chat().await;
    let reads = fixture.lists.reads.load(Ordering::SeqCst);
    let applied_reads = fixture.lists.applied_reads.load(Ordering::SeqCst);
    let before = cold_reads();
    let first = preview(&fixture).await.unwrap();
    assert!(first.available, "{first:?}");
    assert_eq!(first.reason, None);
    assert_eq!(cold_reads() - before, 2, "one saved row, one summary count");
    let facts = serde_json::to_value(&first.facts).unwrap();
    assert_eq!(facts.as_array().map(Vec::len), Some(1), "{facts}");
    assert_eq!(facts[0]["label"], "Summarizer", "{facts}");
    let second = preview(&fixture).await.unwrap();
    assert_eq!(second, first);
    assert!(!fixture.module.has_worker("opencode2", "oc-synthetic"));
    assert_eq!(fixture.lists.reads.load(Ordering::SeqCst), reads);
    assert_eq!(
        fixture.lists.applied_reads.load(Ordering::SeqCst),
        applied_reads
    );

    let answer = run(&fixture, &first.version, "cold-run-1").await;
    assert_eq!(answer["outcome"], "scheduled", "{answer}");
    assert!(fixture.lists.reads.load(Ordering::SeqCst) > reads);
    assert!(saved_target(&fixture).is_some());
    assert_eq!(run(&fixture, &first.version, "cold-run-1").await, answer);
}

/// A chat this module holds no saved state of is not managed, as before:
/// no worker and no read but the one for its row.
#[tokio::test]
async fn a_chat_with_no_saved_state_is_still_not_managed() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::with_summary(false);
    let before = cold_reads();
    let answer = preview(&fixture).await.unwrap();
    assert_eq!(answer.reason.as_deref(), Some("not_managed"));
    assert!(!answer.available);
    assert_eq!(cold_reads() - before, 1);
    assert!(!fixture.module.has_worker("opencode2", "oc-synthetic"));
    assert_eq!(fixture.lists.reads.load(Ordering::SeqCst), 0);
}

/// A chat whose preset has no summarizer is refused at the preview from
/// saved state, with the reason a chat in memory gives; a chat a move holds
/// gets the refusal it gets in memory. Neither makes a worker.
#[tokio::test]
async fn a_cold_preview_refuses_what_saved_state_and_the_gate_decide() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    let answer = preview(&fixture).await.unwrap();
    assert_eq!(answer.reason.as_deref(), Some("summarizer_disabled"));
    assert!(!fixture.module.has_worker("opencode2", "oc-synthetic"));

    let fixture = cold_chat().await;
    let _hold = fixture
        .module
        .journal()
        .hold_for_switch(
            &[("opencode2".to_owned(), "oc-synthetic".to_owned())],
            SwitchKind::Run,
            &destination(),
        )
        .unwrap();
    let refused = preview(&fixture).await.unwrap_err();
    assert_eq!(refused.code, crate::module::session_moving_command().code);
    assert!(!fixture.module.has_worker("opencode2", "oc-synthetic"));
}

/// The run brings the chat up first. A transcript read refused as
/// transient answers `not_ready` and saves no target; the runner refusing
/// this module as the chat's summarizer answers `not_managed`. A run with
/// another version than the cold preview's is `preview_stale`, as for any
/// changed preview.
#[tokio::test]
async fn a_cold_run_that_cannot_start_says_why() {
    let _serial = SERIAL.lock().await;
    let fixture = cold_chat().await;
    let version = preview(&fixture).await.unwrap().version;
    fixture
        .lists
        .read_answers
        .lock()
        .unwrap()
        .push_back(Err(ClientError::refused(
            "transient",
            "content_unreadable: the host did not answer",
        )));
    let answer = run(&fixture, &version, "cold-run-1").await;
    assert_eq!(answer["outcome"], "not_ready", "{answer}");
    assert!(saved_target(&fixture).is_none());

    let fixture = cold_chat().await;
    let version = preview(&fixture).await.unwrap().version;
    let mut refused = ClientError::refused(
        "compaction_not_permitted",
        "the caller is not this session's compaction provider",
    );
    refused.detail = Some(json!({"reason": "session_not_held"}));
    fixture
        .lists
        .read_answers
        .lock()
        .unwrap()
        .push_back(Err(refused));
    let answer = run(&fixture, &version, "cold-run-1").await;
    assert_eq!(answer["outcome"], "not_managed", "{answer}");

    let fixture = cold_chat().await;
    let answer = run(&fixture, "cold:not-this-one", "cold-run-1").await;
    assert_eq!(answer["outcome"], "preview_stale", "{answer}");
}

/// The cold preview's version is a digest of what it read: the saved row's
/// summarizer setting, wrap-up target, retry and status, and the summaries'
/// count and newest one. A new summary written between the preview and the
/// run makes the run `preview_stale`.
#[tokio::test]
async fn a_summary_written_after_the_cold_preview_makes_the_run_stale() {
    let _serial = SERIAL.lock().await;
    let fixture = cold_chat().await;
    let version = preview(&fixture).await.unwrap().version;
    crate::context_db::open_connection(&fixture.path("context.db"), Default::default()).unwrap().execute_batch(
        "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,created_at)
         VALUES ('oc-synthetic','opencode2',1,1,4,'m1','m4','Summary','Content',1);",
    ).unwrap();
    assert_ne!(preview(&fixture).await.unwrap().version, version);
    let answer = run(&fixture, &version, "cold-run-1").await;
    assert_eq!(answer["outcome"], "preview_stale", "{answer}");
}
