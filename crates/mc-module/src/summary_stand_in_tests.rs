//! A chat whose runner refuses reads of the history before its window: a
//! reported revert whose check cannot be read, and the saved witness that
//! lets the summary check be answered from inside the window.

use super::runner_read_retry_tests::refusal;
use super::*;

/// Store these summaries in a fresh `context.db` and load them: each is
/// `(sequence, start, end, end message id)`.
fn with_summaries(session: &mut Session, dir: &std::path::Path, rows: &[(i64, i64, i64, &str)]) {
    let db = ContextDb::create_for_tests(&dir.join("context.db")).unwrap();
    db.with_connection(|conn| {
        for (sequence, start, end, end_id) in rows {
            conn.execute(
                "INSERT INTO compartments (session_id, sequence, start_message, end_message, start_message_id, end_message_id, title, content, p1, created_at, harness) VALUES ('s1', ?1, ?2, ?3, 'start', ?4, 'kept', 'kept history', 'kept history', 1, 'mock')",
                rusqlite::params![sequence, start, end, end_id],
            )
            .map_err(|e| e.to_string())?;
        }
        Ok::<_, String>(())
    })
    .unwrap();
    session.db = Some(Arc::new(db));
    session.features.summarizer = true;
    session.load_summaries();
}

fn stored_ends(session: &Session) -> Vec<i64> {
    session
        .db
        .as_ref()
        .unwrap()
        .compartments("mock", "s1")
        .unwrap()
        .iter()
        .map(|row| row.end_message)
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_reported_revert_whose_walk_is_refused_forgets_from_the_reported_ordinal() {
    let dir = scratch_dir("refused-revert-walk");
    let (mut session, client, _, _, settings) = fixture();
    with_summaries(&mut session, dir.path(), &[(1, 1, 1, "a"), (2, 2, 2, "b")]);
    session
        .index
        .extend(vec![text(1, "a"), text(2, "b"), text(3, "c")]);
    session.index_ready = true;
    // The revert replaced message 2 and everything after it.
    *client.entries.lock().unwrap() = vec![text(1, "a"), text(2, "b2")];
    // The walk's read of message 2 by id is refused.
    client
        .pages
        .lock()
        .unwrap()
        .push_back(Err(refusal("internal_error", None)));
    let mut request = notice(
        &session,
        1,
        client.entries.lock().unwrap().last().map(cursor),
    );
    request
        .events
        .push(Event::TranscriptChanged { from_ordinal: 2 });
    session.notice(&client, &settings, request).await;

    let reads = client.reads.lock().unwrap().clone();
    assert!(
        matches!(&reads[0].select, Select::Mids { mids } if mids == &["b".to_owned()]),
        "the walk read the summary's end message first: {reads:?}"
    );
    assert_eq!(
        session
            .summaries
            .iter()
            .map(|summary| summary.end_message)
            .collect::<Vec<_>>(),
        vec![1],
        "the summary ending at the reported ordinal was kept"
    );
    assert_eq!(stored_ends(&session), vec![1]);
    // The notice went on and read the new branch.
    assert!(session.index_ready);
    assert_eq!(session.index.cursor(), Some(cursor(&text(2, "b2"))));

    // A later answered check finds nothing left to forget.
    let before = client.reads.lock().unwrap().len();
    assert!(matches!(
        session.check_summaries(&client).await,
        SummaryCheck::Whole { forget_from: None }
    ));
    assert_eq!(client.reads.lock().unwrap().len(), before + 1);
}
