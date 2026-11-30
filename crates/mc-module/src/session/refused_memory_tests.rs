//! A session whose memory pack was refused saves nothing about its project
//! or the person. Its memory context comes from Entorhinal as Setup reads
//! it; its summary request admits no memory, and a reply that carries facts
//! or observations anyway leaves no row behind once it is published.

use super::*;
use crate::memory_desk_tests::{context_read_for, first_turn_with_observation, REFUSED};
use crate::memory_profile::{desk_tests, MemoryContext};

/// A head session whose memory context is `context`, with no summaries yet,
/// so its first summary starts at the first message.
fn session_with(dir: &std::path::Path, context: MemoryContext) -> (Session, Settings) {
    let (mut session, settings) = super::super::lifecycle_tests::head_fixture(dir);
    session.set_memory_context(context);
    session.summaries = Default::default();
    session
        .db
        .as_ref()
        .unwrap()
        .with_connection(|conn| conn.execute("DELETE FROM compartments", []))
        .unwrap();
    (session, settings)
}

fn count(db: &ContextDb, table: &str) -> i64 {
    db.with_connection(|conn| {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
    })
    .unwrap()
}

/// Summarize the session's first messages with a reply that carries a fact
/// and an observation, and publish the result as the session does.
async fn summarize_and_publish(session: &mut Session, settings: &Settings) -> Arc<ContextDb> {
    let job = session.begin_summary(settings, 1, 5, true, false);
    let db = Arc::clone(session.db.as_ref().unwrap());
    let result = first_turn_with_observation(&db, &job).await;
    let recall = session.publication_recall(&result.validated, 1_000);
    session
        .store_publication(
            &PendingPublication {
                result,
                recall,
                error: String::new(),
                previous_through: None,
            },
            1_000,
        )
        .unwrap();
    db
}

#[tokio::test]
async fn a_refused_sessions_summary_request_admits_no_memory() {
    // The same session with its pack chosen admits memories, so the refusal
    // is what turns them off.
    let dir = tempfile::tempdir().unwrap();
    let (mut chosen, settings) = session_with(dir.path(), desk_tests::context());
    assert!(
        chosen
            .begin_summary(&settings, 1, 5, true, false)
            .memory_enabled
    );
    for (state, domain, _) in REFUSED {
        let context = context_read_for(domain).await;
        assert_eq!(context.profile.state, state);
        let dir = tempfile::tempdir().unwrap();
        let (mut session, settings) = session_with(dir.path(), context);
        let job = session.begin_summary(&settings, 1, 5, true, false);
        assert!(!job.memory_enabled, "{state}");
    }
}

/// A session that chose a pack it can't write with here (its stored lookup
/// is partial or missing, or the pack it names is gone) admits no memory
/// either, as a pack that is not on this computer.
#[tokio::test]
async fn a_session_whose_pack_cant_be_written_with_admits_no_memory() {
    for (shape, context) in desk_tests::unwritable_contexts() {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, settings) = session_with(dir.path(), context);
        let job = session.begin_summary(&settings, 1, 5, true, false);
        assert!(!job.memory_enabled, "{shape}");
    }
}

#[tokio::test]
async fn a_refused_sessions_summary_keeps_no_fact_and_no_observation() {
    // With its pack chosen, the reply's observation is kept for the review
    // of the person's memories.
    let dir = tempfile::tempdir().unwrap();
    let (mut chosen, settings) = session_with(dir.path(), desk_tests::context());
    let db = summarize_and_publish(&mut chosen, &settings).await;
    assert_eq!(count(&db, "memory_observations"), 1);

    for (state, domain, _) in REFUSED {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, settings) = session_with(dir.path(), context_read_for(domain).await);
        let db = summarize_and_publish(&mut session, &settings).await;
        // The summary itself is published.
        assert!(count(&db, "compartments") > 0, "{state}");
        assert_eq!(count(&db, "memory_observations"), 0, "{state}");
        assert_eq!(count(&db, "memory_pending_facts"), 0, "{state}");
    }
}
