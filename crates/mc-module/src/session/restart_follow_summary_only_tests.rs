use super::*;
use crate::memory_levels::SUMMARY_ONLY_STAGE_KEY;
use crate::summary::follow::tests::{send_and_stop, states_of, End, Runner, RUN};

const AGENT: &str = "agent_0000000000000002";

fn assert_send_recorded_before_transport(runner: &Runner, chat: &Session) {
    let db = chat.db.clone().unwrap();
    let key = chat.key.clone();
    *runner.send_transport.lock().unwrap() = Some(Arc::new(move |child, request| {
        let row: (String, String, String, Option<String>) = db
            .with_connection(|conn| {
                conn.query_row(
                    "SELECT project_path, state, child_session_id,
                            json_extract(request_json, '$.agentMemoryOwner')
                     FROM memory_stage_attempts
                     WHERE stage = 'turn_one' AND session_id = ?1 AND harness = ?2",
                    rusqlite::params![key.session, key.harness],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
            })
            .expect("the summary-only send was recorded before transport");
        assert_eq!(row.0, SUMMARY_ONLY_STAGE_KEY);
        assert_eq!(row.1, "sending");
        assert_eq!(row.2, child.session.session);
        assert_eq!(row.2, request.send_id);
        assert_eq!(row.3, None);
        Box::pin(async { Ok(cortexkit_role_llm_runner::send::SendReply::new("active")) })
    }));
}

async fn start(chat: &Session, settings: &Settings) -> Runner {
    let first = chat.summary_request(settings, 1, 5, true, true);
    assert!(!first.memory_enabled);
    let runner = Runner::new(End::WithFact);
    assert_send_recorded_before_transport(&runner, chat);
    send_and_stop(&runner, chat.db.as_deref().unwrap(), &first).await;
    runner
}

async fn finish(chat: &mut Session, settings: &Settings, runner: &Runner, memory_enabled: bool) {
    let follow = chat
        .restart_follow(settings, &crate::stop_session::Sessions::default())
        .expect("Setup follows the summary-only send");
    assert_eq!(follow.memory_enabled, memory_enabled);
    let db = chat.db.clone().unwrap();
    let result = run::run(runner, Some(&db), &follow).await;
    let summary = result.as_ref().unwrap().as_ref().unwrap();
    assert!(summary.continuation.is_none());
    assert!(summary.validated.facts.is_empty());
    assert_eq!(
        summary.publication.as_ref().unwrap().project,
        SUMMARY_ONLY_STAGE_KEY
    );
    assert!(chat
        .summary_finished(runner, settings, result, 10)
        .await
        .is_none());
    assert!(chat.summarized_through().is_some());
    assert_eq!(states_of(&db), ["published"]);
    assert_eq!(runner.sends(), 1);
    assert_eq!(runner.reports().len(), 1);
    assert!(runner.reports()[0].1.as_ref().unwrap().ends_with(":turn1"));
    let recorded_run: String = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT json_extract(request_json, '$.runId') FROM memory_stage_attempts",
                [],
                |row| row.get(0),
            )
        })
        .unwrap();
    assert_eq!(recorded_run, RUN);
}

#[tokio::test]
async fn projectless_chat_records_before_send_and_follows_the_same_run_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (mut chat, settings) = super::restart_follow_tests::session(dir.path());
    chat.project = None;
    assert!(chat.writable_memory_level().is_none());
    let runner = start(&chat, &settings).await;
    finish(&mut chat, &settings, &runner, false).await;
}

#[tokio::test]
async fn workspace_agent_with_memory_off_records_before_send_and_follows_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (mut chat, mut settings) = super::restart_follow_tests::session(dir.path());
    chat.project = None;
    chat.agent_id = Some(AGENT.into());
    chat.memory_context.as_mut().unwrap().workspace_head =
        Some(crate::memory_context::WorkspaceHead {
            agent: AGENT.into(),
            workspace: "wk-summary".into(),
        });
    assert!(chat.writable_memory_level().is_some());
    settings.memory_enabled = false;
    let runner = start(&chat, &settings).await;
    finish(&mut chat, &settings, &runner, false).await;
}

#[tokio::test]
async fn acquiring_a_project_keeps_the_open_summary_without_sending_or_writing_facts() {
    let dir = tempfile::tempdir().unwrap();
    let (mut chat, mut settings) = super::restart_follow_tests::session(dir.path());
    let project = chat.project.take().unwrap();
    let context = chat.memory_context.take().unwrap();
    let original = crate::summary::prompts::SummaryPrompts::for_context(None).unwrap();
    let current = crate::summary::prompts::SummaryPrompts::for_context(Some(&context)).unwrap();
    assert_ne!(original.digest, current.digest);
    let runner = start(&chat, &settings).await;
    chat.project = Some(project);
    chat.set_memory_context(context);
    settings.memory_enabled = true;
    finish(&mut chat, &settings, &runner, true).await;
}

#[tokio::test]
async fn acquiring_an_agent_level_publishes_only_the_original_summary() {
    let dir = tempfile::tempdir().unwrap();
    let (mut chat, mut settings) = super::restart_follow_tests::session(dir.path());
    chat.project = None;
    chat.agent_id = Some(AGENT.into());
    chat.memory_context.as_mut().unwrap().workspace_head =
        Some(crate::memory_context::WorkspaceHead {
            agent: AGENT.into(),
            workspace: "wk-summary".into(),
        });
    settings.memory_enabled = false;
    let runner = start(&chat, &settings).await;
    settings.memory_enabled = true;
    finish(&mut chat, &settings, &runner, true).await;
}

#[test]
fn losing_the_project_does_not_consume_a_projects_open_send() {
    let dir = tempfile::tempdir().unwrap();
    let (mut chat, settings) = super::restart_follow_tests::session(dir.path());
    super::restart_follow_tests::keep_dispatched_as(&chat, false, None);
    let project = chat.project.take();
    let stops = crate::stop_session::Sessions::default();
    assert!(chat.restart_follow(&settings, &stops).is_none());
    chat.project = project;
    assert!(chat.restart_follow(&settings, &stops).is_some());
}

#[test]
fn the_summary_only_key_confers_no_writable_level_even_if_stamped_on_a_session() {
    let dir = tempfile::tempdir().unwrap();
    let (mut chat, settings) = super::restart_follow_tests::session(dir.path());
    assert!(chat.writable_memory_level().is_some());
    chat.project.as_mut().unwrap().id = SUMMARY_ONLY_STAGE_KEY.into();
    assert!(chat.writable_memory_level().is_none());
    let request = chat.summary_request(&settings, 1, 5, true, true);
    assert!(request.project.is_none());
    assert!(!request.memory_enabled);
    use crate::summary::validate::{PrimerCandidate, ValidatedChunk};
    let mut validated = ValidatedChunk::default();
    validated.primer_candidates.push(PrimerCandidate {
        question: "Why?".into(),
        origin_compartment_index: None,
    });
    let recall = chat.publication_recall(&validated, 1);
    assert!(recall.project.is_none());
    assert!(recall.primer.is_none());
}
