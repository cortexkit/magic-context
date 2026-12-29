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

/// Until Entorhinal's first answer nobody knows whose pack an observation
/// about the person would count as, so the summary keeps none. It still takes
/// the project's facts, and the first answer ends the wait.
#[tokio::test]
async fn a_summary_before_entorhinals_first_answer_keeps_no_observation() {
    use crate::memory_context::ContextAnswer;
    let silent = crate::memory_profile::resolve(
        &ContextAnswer::NotAnswering,
        &ContextAnswer::NotAnswering,
        &[],
    );
    assert_eq!(silent.profile.state, "entorhinal_not_answering");
    for (context, observations) in [(silent, 0), (desk_tests::context(), 1)] {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, settings) = session_with(dir.path(), context);
        assert!(
            session
                .begin_summary(&settings, 1, 5, true, false)
                .memory_enabled,
            "the summary still takes the project's facts"
        );
        let db = summarize_and_publish(&mut session, &settings).await;
        assert!(count(&db, "compartments") > 0);
        assert_eq!(count(&db, "memory_observations"), observations);
    }
}

/// A refused session keeps no primer candidate either: a stored candidate is
/// input the nightly primer tasks recall and promote later. Nothing else of
/// what the reply carries about memory is kept; its events stay with its
/// summaries, as part of the session's own history.
#[tokio::test]
async fn a_refused_sessions_summary_keeps_no_primer_candidate_but_its_events() {
    const TABLES: [&str; 7] = [
        "memory_observations",
        "memory_pending_facts",
        "memories",
        "mural_manifest",
        "docs_proposals",
        "primer_candidates",
        "compartment_events",
    ];
    let published = |db: &ContextDb, before: [i64; 7]| -> Vec<(&str, i64)> {
        TABLES
            .into_iter()
            .zip(before)
            .map(|(table, before)| (table, count(db, table) - before))
            .collect()
    };
    let summarize = |session: &mut Session, settings: &Settings| {
        let job = session.begin_summary(settings, 1, 5, true, false);
        let db = Arc::clone(session.db.as_ref().unwrap());
        async move {
            let result =
                crate::memory_desk_tests::first_turn_with_every_side_channel(&db, &job).await;
            (db, result)
        }
    };
    // With its pack chosen the session keeps its primer candidate.
    let dir = tempfile::tempdir().unwrap();
    let (mut chosen, settings) = session_with(dir.path(), desk_tests::context());
    let db = Arc::clone(chosen.db.as_ref().unwrap());
    let before = TABLES.map(|table| count(&db, table));
    let (db, result) = summarize(&mut chosen, &settings).await;
    let recall = chosen.publication_recall(&result.validated, 2_000);
    chosen
        .store_publication(
            &PendingPublication {
                result,
                recall,
                error: String::new(),
                previous_through: None,
            },
            2_000,
        )
        .unwrap();
    let kept = published(&db, before);
    assert_eq!(kept[5], ("primer_candidates", 1));
    assert_eq!(kept[6], ("compartment_events", 1));

    for (state, domain, _) in REFUSED {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, settings) = session_with(dir.path(), context_read_for(domain).await);
        let db = Arc::clone(session.db.as_ref().unwrap());
        let before = TABLES.map(|table| count(&db, table));
        let (db, result) = summarize(&mut session, &settings).await;
        let recall = session.publication_recall(&result.validated, 2_000);
        session
            .store_publication(
                &PendingPublication {
                    result,
                    recall,
                    error: String::new(),
                    previous_through: None,
                },
                2_000,
            )
            .unwrap();
        assert!(count(&db, "compartments") > 0, "{state}");
        assert_eq!(
            published(&db, before),
            [
                ("memory_observations", 0),
                ("memory_pending_facts", 0),
                ("memories", 0),
                ("mural_manifest", 0),
                ("docs_proposals", 0),
                ("primer_candidates", 0),
                ("compartment_events", 1),
            ],
            "{state}"
        );
    }
}

/// Only a refused pack drops the reply's primer candidate. A session whose
/// memory the person switched off keeps it, as it always did; its
/// observations still go, as they were never asked for.
#[tokio::test]
async fn a_session_with_memory_switched_off_keeps_its_primer_candidate() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, mut settings) = super::super::lifecycle_tests::head_fixture(dir.path());
    session.summaries = Default::default();
    let db = Arc::clone(session.db.as_ref().unwrap());
    db.with_connection(|conn| conn.execute("DELETE FROM compartments", []))
        .unwrap();
    settings.memory_enabled = false;
    let before = ["primer_candidates", "memory_observations"].map(|table| count(&db, table));
    let job = session.begin_summary(&settings, 1, 5, true, false);
    assert!(!job.memory_enabled);
    let result = crate::memory_desk_tests::first_turn_with_every_side_channel(&db, &job).await;
    assert_eq!(result.validated.primer_candidates.len(), 1);
    let recall = session.publication_recall(&result.validated, 2_000);
    session
        .store_publication(
            &PendingPublication {
                result,
                recall,
                error: String::new(),
                previous_through: None,
            },
            2_000,
        )
        .unwrap();
    assert!(count(&db, "compartments") > 0);
    let after = ["primer_candidates", "memory_observations"].map(|table| count(&db, table));
    assert_eq!(
        [after[0] - before[0], after[1] - before[1]],
        [1, 0],
        "primer candidates and observations kept"
    );
}

/// A summary asks for observations about the person only while the nightly
/// review that reads them can run, and a reply that carries some anyway leaves
/// none in the store. For its first eight weeks this module told every summary
/// that no review ran, although it did.
#[tokio::test]
async fn a_summary_notes_what_it_learns_about_the_person_only_for_a_running_review() {
    const SKIP: &str = "<user_observation_extraction>disabled";
    for (memory, review) in [(true, true), (true, false), (false, true)] {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, mut settings) = session_with(dir.path(), desk_tests::context());
        settings.memory_enabled = memory;
        settings.observes_person = review;
        let db = Arc::clone(session.db.as_ref().unwrap());
        let before = count(&db, "memory_observations");
        let job = session.begin_summary(&settings, 1, 5, true, false);
        let (result, prompt) =
            crate::memory_desk_tests::first_turn_with_observation_and_prompt(&db, &job).await;
        let asked = memory && review;
        assert_eq!(prompt.contains(SKIP), !asked, "{memory} {review}");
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
        assert!(count(&db, "compartments") > 0);
        assert_eq!(
            count(&db, "memory_observations") - before,
            i64::from(asked),
            "{memory} {review}"
        );
    }
}
