//! A session set up in a new module process follows the first turn an
//! earlier process sent for it, as its one summary run.

use super::*;
use crate::memory_profile::desk_tests;
use crate::summary::run::account_wait_send_tests::{Answer, Client};
use crate::summary::two_pass::turn_one;

fn session(dir: &std::path::Path) -> (Session, Settings) {
    let (mut session, settings) = super::super::lifecycle_tests::head_fixture(dir);
    session.set_memory_context(desk_tests::context());
    session.summaries = Default::default();
    session
        .db
        .as_ref()
        .unwrap()
        .with_connection(|conn| conn.execute("DELETE FROM compartments", []))
        .unwrap();
    (session, settings)
}

/// Keep a first turn over messages 1 to 4 whose run the runner named, as an
/// earlier module process leaves it.
fn keep_dispatched(session: &Session) {
    let pack =
        crate::summary::prompts::SummaryPrompts::for_context(session.memory_context.as_ref())
            .unwrap()
            .categories
            .pack()
            .map(str::to_owned);
    let shape = turn_one::Shape {
        chunk_tokens: 10_000,
        memory_enabled: true,
        route_key: "test/model".into(),
        child_harness: session.key.harness.clone(),
        context_window: 400_000,
        output_tokens: 32_000,
        memory_pack: pack,
        source_digest: "digest".into(),
        ..turn_one::Shape::default()
    };
    session
        .db
        .as_ref()
        .unwrap()
        .with_connection(|conn| -> rusqlite::Result<()> {
            let send = turn_one::allocate(
                conn,
                &turn_one::SendInput {
                    project: session.writable_memory_level().unwrap(),
                    session: &session.key.session,
                    harness: &session.key.harness,
                    carrier: &format!("ck-mc:{}", session.key.runner),
                    chunk: (1, 4),
                    model: serde_json::json!({"provider": "test", "model": "model", "variant": null, "decision": "d"}),
                    child: "child",
                    shape: &shape,
                },
                run::now_ms(),
            )?;
            turn_one::dispatched(
                conn,
                &send.stage_key,
                "child",
                "run-1",
                "identity",
                &turn_one::Sent::default(),
            )?;
            conn.execute(
                "UPDATE memory_stage_attempts SET request_json = json_set(request_json, '$.moduleRun', 'an earlier process')",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    // A new process starts: it reads which chats have one open.
    crate::summary::follow::read_at_start(session.db.as_ref().unwrap());
}

fn visits(session: &Session) -> Option<i64> {
    session
        .db
        .as_ref()
        .unwrap()
        .with_connection(|conn| {
            conn.query_row(
                "SELECT json_extract(request_json, '$.recoveryVisits') FROM memory_stage_attempts",
                [],
                |row| row.get(0),
            )
        })
        .unwrap()
}

#[tokio::test]
async fn a_session_set_up_after_a_restart_follows_its_first_turn_as_its_summary_run() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    keep_dispatched(&session);
    let request = session
        .restart_follow(&settings)
        .expect("the record is followed");
    assert!(request.follow.is_some());
    assert_eq!((request.from, request.until), (1, 5));
    assert!(
        session.summarizing,
        "no ordinary run starts beside the follow"
    );
    assert_eq!(visits(&session), Some(1));
    assert!(session.restart_follow(&settings).is_none());
}

#[tokio::test]
async fn a_session_already_summarizing_starts_no_follow() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    keep_dispatched(&session);
    session.summarizing = true;
    assert!(session.restart_follow(&settings).is_none());
    assert_eq!(visits(&session), None, "the record is not touched");
}

#[tokio::test]
async fn a_follow_with_nothing_to_publish_leaves_the_next_pass_free_to_send() {
    let client = Client::new(Answer::RefuseSend);
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    keep_dispatched(&session);
    let _request = session.restart_follow(&settings).unwrap();
    session
        .summary_finished(&client, &settings, Ok(None), 1)
        .await;
    assert!(!session.summarizing);
    assert!(session.no_progress.is_none());
    // An ordinary run that found nothing does hold the next one back.
    let _request = session.begin_summary(&settings, 1, 5, false, false);
    session
        .summary_finished(&client, &settings, Ok(None), 1)
        .await;
    assert!(session.no_progress.is_some());
}

#[tokio::test]
async fn a_chat_set_up_twice_in_one_process_looks_its_record_up_once() {
    let client = Client::new(Answer::RefuseSend);
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    keep_dispatched(&session);
    let first = session
        .restart_follow(&settings)
        .expect("followed at the first Setup");
    // The follow ended with the run's outcome still unknown: the record
    // stays open for a later process.
    session
        .summary_finished(&client, &settings, Ok(None), 1)
        .await;
    drop(first);
    assert!(
        session.restart_follow(&settings).is_none(),
        "the second Setup follows nothing"
    );
    assert_eq!(visits(&session), Some(1), "and reads no record again");
}

#[tokio::test]
async fn a_wrapup_saved_before_a_restart_waits_for_the_followed_run() {
    let client = Client::new(Answer::RefuseSend);
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    let last = session.index.entries().last().unwrap();
    let target = crate::session::wrapup::Target {
        until: last.ordinal + 1,
        last_mid: last.mid.clone(),
    };
    // Restored from the store at Setup, as a new process restores it.
    session.wrapup_target = Some(target.clone());
    keep_dispatched(&session);
    let _request = session
        .restart_follow(&settings)
        .expect("the record is followed");
    assert!(
        session.wrapup_summary_due(&settings).is_none(),
        "no wrap-up run starts beside the followed one"
    );
    session
        .summary_finished(&client, &settings, Ok(None), 1)
        .await;
    assert_eq!(
        session.wrapup_target,
        Some(target),
        "the wrap-up still waits for its summary"
    );
}
