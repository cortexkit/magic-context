//! A chat whose runner refuses reads of the history before its window: a
//! reported revert whose check cannot be read, and the saved witness (the
//! cut message and the message after it, see `session::stand_in`) that lets
//! the summary check be answered from inside the window.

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

#[tokio::test(start_paused = true)]
async fn a_refusal_before_the_window_does_not_hold_a_read_inside_it_and_the_reverse() {
    let (mut session, client, _, _, _) = fixture();
    *client.entries.lock().unwrap() = vec![text(1, "a"), text(2, "b"), text(3, "c")];
    session.cut = Some(2);
    session.index = Index::starting_at(2);
    let newest = Some(cursor(&text(3, "c")));

    // A read from the cut message is refused with a retry time.
    client
        .pages
        .lock()
        .unwrap()
        .push_back(Err(refusal("transient", Some(10_000))));
    assert!(
        !session
            .read_until_from(&client, newest.as_ref(), true, Some(1))
            .await
    );
    // The same read waits; a read after the cut message is still sent.
    assert!(
        !session
            .read_until_from(&client, newest.as_ref(), true, Some(1))
            .await
    );
    assert_eq!(client.reads.lock().unwrap().len(), 1);
    session.index = Index::starting_at(3);
    assert!(
        session
            .read_until_from(&client, newest.as_ref(), true, Some(2))
            .await
    );
    assert_eq!(client.reads.lock().unwrap().len(), 2);

    // The reverse: a refused read after the cut message holds only its kind.
    client
        .pages
        .lock()
        .unwrap()
        .push_back(Err(refusal("transient", Some(10_000))));
    tokio::time::advance(std::time::Duration::from_secs(10)).await;
    session.index = Index::starting_at(3);
    assert!(
        !session
            .read_until_from(&client, newest.as_ref(), true, Some(2))
            .await
    );
    assert!(
        !session
            .read_until_from(&client, newest.as_ref(), true, Some(2))
            .await
    );
    assert_eq!(client.reads.lock().unwrap().len(), 3);
    session.index = Index::starting_at(2);
    assert!(
        session
            .read_until_from(&client, newest.as_ref(), true, Some(1))
            .await
    );
    assert_eq!(client.reads.lock().unwrap().len(), 4);
}

// ---- The stand-in, the anchor and the owed check ----

/// A session after a restart whose summaries end at `ends` (oldest first;
/// the newest ends at the cut message), with the cut there, the index
/// starting at it, and `witness` saved. The runner holds `transcript`.
fn restarted(
    dir: &std::path::Path,
    ends: &[(i64, &str)],
    witness: Option<(u64, &str, u64, &str)>,
    transcript: Vec<Entry>,
) -> (Session, Client, Route, SetupRequest, Settings) {
    let (mut session, client, route, mut setup, settings) = fixture();
    let mut start = 1;
    let rows: Vec<(i64, i64, i64, &str)> = ends
        .iter()
        .enumerate()
        .map(|(at, (end, id))| {
            let row = (at as i64 + 1, start, *end, *id);
            start = end + 1;
            row
        })
        .collect();
    with_summaries(&mut session, dir, &rows);
    let cut = ends.last().unwrap().0 as u64;
    session.cut = Some(cut);
    session.index = Index::starting_at(cut);
    session.witness = witness.map(|(cut_ordinal, cut_mid, next_ordinal, next_mid)| {
        crate::session::stand_in::SummaryWitness {
            cut_ordinal,
            cut_mid: cut_mid.into(),
            next_ordinal,
            next_mid: next_mid.into(),
        }
    });
    setup.newest = transcript.last().map(cursor);
    *client.entries.lock().unwrap() = transcript;
    (session, client, route, setup, settings)
}

fn abcd() -> Vec<Entry> {
    vec![text(1, "a"), text(2, "b"), text(3, "c"), text(4, "d")]
}

fn refuse_next_read(client: &Client, code: &str) {
    client
        .pages
        .lock()
        .unwrap()
        .push_back(Err(refusal(code, None)));
}

fn selects(client: &Client) -> Vec<Select> {
    client
        .reads
        .lock()
        .unwrap()
        .iter()
        .map(|read| read.select.clone())
        .collect()
}

fn after(ordinal: u64) -> impl Fn(&Select) -> bool {
    move |select| matches!(select, Select::After { after_ordinal: Some(at), .. } if *at == ordinal)
}

fn by_id(mid: &'static str) -> impl Fn(&Select) -> bool {
    move |select| matches!(select, Select::Mids { mids } if mids == &[mid.to_owned()])
}

async fn set_up(
    session: &mut Session,
    client: &Client,
    route: &Route,
    setup: &SetupRequest,
    settings: &Settings,
) {
    let features = session.features;
    session
        .setup(client, settings, route, setup, features)
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_refused_cut_read_with_the_saved_message_after_it_builds_views_from_inside_the_window() {
    let dir = scratch_dir("stand-in-builds");
    let (mut session, client, route, setup, settings) =
        restarted(dir.path(), &[(2, "b")], Some((2, "b", 3, "c")), abcd());
    // The check's read of the cut message by id is refused.
    refuse_next_read(&client, "internal_error");
    set_up(&mut session, &client, &route, &setup, &settings).await;

    let reads = selects(&client);
    assert!(by_id("b")(&reads[0]), "{reads:?}");
    // One extra read, of one entry inside the window, then the index from
    // the message after the cut message: the cut message is not read again.
    assert!(
        matches!(
            &reads[1],
            Select::After {
                after_ordinal: Some(2),
                limit: Some(1)
            }
        ),
        "{reads:?}"
    );
    assert!(after(2)(&reads[2]), "{reads:?}");
    assert!(
        !reads.iter().any(after(1)),
        "the cut message was read again: {reads:?}"
    );
    assert!(session.index_ready);
    assert_eq!(
        session.index.cut_anchor(),
        Some(&crate::index::CutAnchor {
            ordinal: 2,
            mid: "b".into()
        })
    );
    assert_eq!(
        session
            .index
            .entries()
            .iter()
            .map(|e| e.ordinal)
            .collect::<Vec<_>>(),
        vec![3, 4]
    );
    // The view built cuts where the runner's cut is, through the cut message.
    let (ops, cut) = session.history_ops(&settings, false);
    assert_eq!(cut, Some(2));
    assert!(ops.contains(&EditOp::Cut {
        through: "b".into()
    }));
    let (view, _) = session.build(&settings, None, false, None);
    let view = view.expect("a view is built");
    assert!(view.edits.iter().any(|edit| edit.op
        == EditOp::Cut {
            through: "b".into()
        }));
    // Never content: the search snapshot and the app projection start after it.
    let mark = session.search_mark();
    assert_eq!(mark.base, 3);
    assert!(mark.entries.iter().all(|entry| entry.ordinal > 2));
    // Nothing writes a witness while the anchor stands.
    session.witness = None;
    session.refresh_witness();
    assert_eq!(session.witness, None);
}

#[tokio::test(start_paused = true)]
async fn another_message_after_the_cut_message_leaves_the_check_failed() {
    let dir = scratch_dir("stand-in-other");
    let transcript = vec![text(1, "a"), text(2, "b"), text(3, "c2"), text(4, "d")];
    let (mut session, client, route, setup, settings) =
        restarted(dir.path(), &[(2, "b")], Some((2, "b", 3, "c")), transcript);
    refuse_next_read(&client, "transient");
    set_up(&mut session, &client, &route, &setup, &settings).await;
    assert!(!session.index_ready);
    assert!(session.index.cut_anchor().is_none());
    assert_eq!(selects(&client).len(), 2, "{:?}", selects(&client));
}

#[tokio::test(start_paused = true)]
async fn a_refused_read_inside_the_window_leaves_the_check_failed() {
    let dir = scratch_dir("stand-in-inside-refused");
    let (mut session, client, route, setup, settings) =
        restarted(dir.path(), &[(2, "b")], Some((2, "b", 3, "c")), abcd());
    refuse_next_read(&client, "internal_error");
    refuse_next_read(&client, "internal_error");
    set_up(&mut session, &client, &route, &setup, &settings).await;
    assert!(!session.index_ready);
    assert!(session.index.cut_anchor().is_none());
}

#[tokio::test(start_paused = true)]
async fn without_a_saved_witness_nothing_stands_in() {
    let dir = scratch_dir("stand-in-no-witness");
    let (mut session, client, route, setup, settings) =
        restarted(dir.path(), &[(2, "b")], None, abcd());
    refuse_next_read(&client, "internal_error");
    set_up(&mut session, &client, &route, &setup, &settings).await;
    assert!(!session.index_ready);
    assert_eq!(selects(&client).len(), 1, "no read inside the window");
}

#[tokio::test(start_paused = true)]
async fn a_witness_for_another_cut_message_is_ignored() {
    let dir = scratch_dir("stand-in-other-cut");
    let (mut session, client, route, setup, settings) =
        restarted(dir.path(), &[(2, "b")], Some((1, "a", 2, "b")), abcd());
    refuse_next_read(&client, "internal_error");
    set_up(&mut session, &client, &route, &setup, &settings).await;
    assert!(!session.index_ready);
    assert_eq!(selects(&client).len(), 1, "no read inside the window");
}

#[tokio::test(start_paused = true)]
async fn an_answered_check_that_finds_the_summaries_missing_holds_without_a_stand_in() {
    let dir = scratch_dir("stand-in-answered-missing");
    let transcript = vec![
        text(1, "a2"),
        text(2, "b2"),
        text(3, "c2"),
        text(4, "d2"),
        text(5, "e"),
        text(6, "f"),
    ];
    let (mut session, client, route, setup, settings) = restarted(
        dir.path(),
        &[(1, "a"), (2, "b"), (3, "c"), (4, "d")],
        Some((4, "d", 5, "e")),
        transcript,
    );
    set_up(&mut session, &client, &route, &setup, &settings).await;
    assert!(session.transcript_behind.is_some());
    assert!(
        selects(&client)
            .iter()
            .all(|select| matches!(select, Select::Mids { .. })),
        "the stand-in ran: {:?}",
        selects(&client)
    );
}

#[tokio::test(start_paused = true)]
async fn a_held_chat_whose_check_is_refused_stays_held_without_a_stand_in() {
    let dir = scratch_dir("stand-in-held");
    let (mut session, client, route, setup, settings) =
        restarted(dir.path(), &[(2, "b")], Some((2, "b", 3, "c")), abcd());
    session.hold_transcript_behind(4, None);
    refuse_next_read(&client, "internal_error");
    set_up(&mut session, &client, &route, &setup, &settings).await;
    assert!(session.transcript_behind.is_some());
    assert!(!session.index_ready);
    refuse_next_read(&client, "internal_error");
    let request = notice(&session, 1, setup.newest.clone());
    session.notice(&client, &settings, request).await;
    assert!(session.transcript_behind.is_some());
    assert_eq!(selects(&client).len(), 2, "{:?}", selects(&client));
}

#[tokio::test(start_paused = true)]
async fn a_reported_revert_with_a_refused_walk_is_not_stood_in() {
    let dir = scratch_dir("stand-in-explicit");
    let (mut session, client, route, setup, settings) =
        restarted(dir.path(), &[(2, "b")], Some((2, "b", 3, "c")), abcd());
    set_up(&mut session, &client, &route, &setup, &settings).await;
    assert!(session.index_ready);
    let before = selects(&client).len();
    refuse_next_read(&client, "internal_error");
    let mut request = notice(&session, 1, setup.newest.clone());
    request
        .events
        .push(Event::TranscriptChanged { from_ordinal: 2 });
    session.notice(&client, &settings, request).await;
    let reads = selects(&client)[before..].to_vec();
    assert!(by_id("b")(&reads[0]), "{reads:?}");
    assert!(
        !reads
            .iter()
            .any(|select| matches!(select, Select::After { limit: Some(1), .. })),
        "the stand-in ran for a reported revert: {reads:?}"
    );
    assert!(session.summaries.is_empty());
}

/// The state the stand-in leaves: the cut message held by its anchor.
async fn stood_in(
    dir: &std::path::Path,
    ends: &[(i64, &str)],
    witness: (u64, &str, u64, &str),
    transcript: Vec<Entry>,
) -> (Session, Client, Settings, SetupRequest) {
    let (mut session, client, route, setup, settings) =
        restarted(dir, ends, Some(witness), transcript);
    refuse_next_read(&client, "internal_error");
    set_up(&mut session, &client, &route, &setup, &settings).await;
    assert!(session.index.cut_anchor().is_some());
    assert!(session.index_ready);
    (session, client, settings, setup)
}

#[tokio::test(start_paused = true)]
async fn the_cut_message_is_read_again_after_the_wait_and_takes_the_anchors_place() {
    let dir = scratch_dir("stand-in-later-whole");
    let (mut session, client, settings, setup) =
        stood_in(dir.path(), &[(2, "b")], (2, "b", 3, "c"), abcd()).await;
    let held: Vec<Entry> = session.index.entries().to_vec();
    let before = selects(&client).len();
    // Before the wait, a notice reads nothing before the window.
    tokio::time::advance(std::time::Duration::from_secs(10 * 60 - 1)).await;
    let request = notice(&session, 1, setup.newest.clone());
    session.notice(&client, &settings, request).await;
    assert!(!selects(&client)[before..].iter().any(after(1)));
    assert!(session.index.cut_anchor().is_some());

    tokio::time::advance(std::time::Duration::from_secs(1)).await;
    let request = notice(&session, 2, setup.newest.clone());
    session.notice(&client, &settings, request).await;
    assert!(selects(&client)[before..].iter().any(after(1)));
    assert!(session.index.cut_anchor().is_none());
    assert!(!session.owed.check_unanswered);
    // The real cut message went in front; nothing after it was read again.
    assert_eq!(session.index.entries()[0].mid, "b");
    assert_eq!(&session.index.entries()[1..], held.as_slice());
    assert!(session.index_ready);
    // Now the witness is written again from the real cut message.
    session.witness = None;
    session.refresh_witness();
    assert_eq!(
        session
            .witness
            .as_ref()
            .map(|w| (w.cut_ordinal, w.next_mid.as_str())),
        Some((2, "c"))
    );
}

#[tokio::test(start_paused = true)]
async fn another_cut_message_read_after_the_wait_runs_the_check_and_can_hold() {
    let dir = scratch_dir("stand-in-later-behind");
    let transcript = vec![
        text(1, "a"),
        text(2, "b"),
        text(3, "c"),
        text(4, "d"),
        text(5, "e"),
        text(6, "f"),
    ];
    let (mut session, client, settings, setup) = stood_in(
        dir.path(),
        &[(1, "a"), (2, "b"), (3, "c"), (4, "d")],
        (4, "d", 5, "e"),
        transcript,
    )
    .await;
    // The runner's history before the window now differs everywhere.
    *client.entries.lock().unwrap() = vec![
        text(1, "a2"),
        text(2, "b2"),
        text(3, "c2"),
        text(4, "d2"),
        text(5, "e"),
        text(6, "f"),
    ];
    let before = selects(&client).len();
    tokio::time::advance(std::time::Duration::from_secs(10 * 60)).await;
    let request = notice(&session, 1, setup.newest.clone());
    session.notice(&client, &settings, request).await;
    let reads = selects(&client)[before..].to_vec();
    assert!(after(3)(&reads[0]), "{reads:?}");
    assert!(by_id("d")(&reads[1]), "the check by id ran: {reads:?}");
    assert!(session.transcript_behind.is_some());
    assert!(!session.index_ready);
}

#[tokio::test(start_paused = true)]
async fn the_index_read_from_the_cut_message_refused_is_stood_in_when_the_check_answered() {
    // A summary published after the cut, so the check
    // reads inside the window and answers, while the index read from the cut
    // message is refused.
    let dir = scratch_dir("stand-in-index-read");
    let (mut session, client, route, setup, settings) = restarted(
        dir.path(),
        &[(2, "b"), (3, "c")],
        Some((2, "b", 3, "c")),
        abcd(),
    );
    session.cut = Some(2);
    session.index = Index::starting_at(2);
    // The check reads "c" by id, inside the window, and it answers; the
    // index read from the cut message is refused.
    client
        .pages
        .lock()
        .unwrap()
        .push_back(Ok(ReadPage::new(vec![text(3, "c")], {
            let mut head = Head::new();
            head.newest = setup.newest.clone();
            head
        })));
    refuse_next_read(&client, "transient");
    set_up(&mut session, &client, &route, &setup, &settings).await;
    let reads = selects(&client);
    assert!(by_id("c")(&reads[0]), "{reads:?}");
    assert!(after(1)(&reads[1]), "{reads:?}");
    assert!(
        matches!(
            &reads[2],
            Select::After {
                after_ordinal: Some(2),
                limit: Some(1)
            }
        ),
        "{reads:?}"
    );
    assert!(session.index_ready);
    assert!(session.index.cut_anchor().is_some());
}

#[tokio::test(start_paused = true)]
async fn after_an_unanswered_check_no_view_is_built_until_the_check_answers() {
    let dir = scratch_dir("owed-no-view");
    let transcript = vec![text(1, "a"), text(2, "b2"), text(3, "c"), text(4, "d")];
    let (mut session, client, route, setup, settings) =
        restarted(dir.path(), &[(2, "b")], None, transcript);
    refuse_next_read(&client, "internal_error");
    set_up(&mut session, &client, &route, &setup, &settings).await;
    assert!(!session.index_ready);
    // A later notice reads the index from the cut message: it holds another
    // message there, so the check by id runs before any view.
    let request = notice(&session, 1, setup.newest.clone());
    session.notice(&client, &settings, request).await;
    assert!(
        selects(&client).iter().skip(1).any(by_id("b")),
        "{:?}",
        selects(&client)
    );
    assert!(
        session.summaries.is_empty(),
        "the answered check forgot the summary"
    );
}

// ---- When the witness is written ----

/// A ready index holding the real cut message "b" at 2 and "c" after it.
fn ready_at_cut(dir: &std::path::Path) -> Session {
    let (mut session, _, _, _, _) = restarted(dir, &[(2, "b")], None, abcd());
    session.index.extend(vec![text(2, "b"), text(3, "c")]);
    session.index_ready = true;
    session
}

fn witnessed(session: &Session) -> Option<(u64, String, u64, String)> {
    session.witness.as_ref().map(|w| {
        (
            w.cut_ordinal,
            w.cut_mid.clone(),
            w.next_ordinal,
            w.next_mid.clone(),
        )
    })
}

#[test]
fn the_witness_is_written_from_a_ready_index_holding_the_cut_message_and_the_next() {
    let dir = scratch_dir("witness-written");
    let mut session = ready_at_cut(dir.path());
    session.refresh_witness();
    assert_eq!(witnessed(&session), Some((2, "b".into(), 3, "c".into())));
    assert_eq!(session.durable().summary_witness, session.witness);
}

#[test]
fn the_witness_is_not_written_from_an_index_that_is_not_ready() {
    let dir = scratch_dir("witness-not-ready");
    let mut session = ready_at_cut(dir.path());
    session.index_ready = false;
    session.refresh_witness();
    assert_eq!(witnessed(&session), None);
}

#[test]
fn the_witness_is_not_written_while_the_chat_is_held() {
    let dir = scratch_dir("witness-held");
    let mut session = ready_at_cut(dir.path());
    session.transcript_behind = Some(1);
    session.refresh_witness();
    assert_eq!(witnessed(&session), None);
}

#[test]
fn the_witness_is_not_written_when_the_cut_message_has_another_id() {
    let dir = scratch_dir("witness-other-id");
    let (mut session, _, _, _, _) = restarted(dir.path(), &[(2, "b")], None, abcd());
    session.index.extend(vec![text(2, "b2"), text(3, "c")]);
    session.index_ready = true;
    session.refresh_witness();
    assert_eq!(witnessed(&session), None);
}

#[test]
fn the_witness_is_cleared_when_no_message_after_the_cut_message_is_known() {
    let dir = scratch_dir("witness-cleared");
    let mut session = ready_at_cut(dir.path());
    session.refresh_witness();
    session.index.truncate(3);
    session.refresh_witness();
    assert_eq!(witnessed(&session), None);
}

#[test]
fn the_witness_is_replaced_when_the_cut_message_changes() {
    let dir = scratch_dir("witness-replaced");
    let (mut session, _, _, _, _) = restarted(dir.path(), &[(2, "b"), (3, "c")], None, abcd());
    session.cut = Some(2);
    session.index = Index::starting_at(2);
    session
        .index
        .extend(vec![text(2, "b"), text(3, "c"), text(4, "d")]);
    session.index_ready = true;
    session.refresh_witness();
    assert_eq!(witnessed(&session), Some((2, "b".into(), 3, "c".into())));
    session.cut = Some(3);
    session.index.prune_before(3);
    session.refresh_witness();
    assert_eq!(witnessed(&session), Some((3, "c".into(), 4, "d".into())));
}

#[tokio::test(start_paused = true)]
async fn a_failed_delete_of_reverted_summaries_leaves_a_witness_for_another_cut_message() {
    let dir = scratch_dir("witness-failed-delete");
    let (mut session, client, route, mut setup, settings) =
        restarted(dir.path(), &[(1, "a"), (2, "b")], None, abcd());
    session
        .index
        .extend(vec![text(2, "b"), text(3, "c"), text(4, "d")]);
    session.index_ready = true;
    session.refresh_witness();
    assert_eq!(witnessed(&session), Some((2, "b".into(), 3, "c".into())));
    session
        .db
        .as_ref()
        .unwrap()
        .with_connection(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER keep_summaries BEFORE DELETE ON compartments BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .map_err(|e| e.to_string())
        })
        .unwrap();
    // A revert reaches the cut message; deleting its summary fails, and
    // memory lets it go anyway.
    session.invalidate_transcript_from(2);
    assert_eq!(stored_ends(&session), vec![1, 2]);
    session.refresh_witness();
    let durable = session.durable();

    // After a restart the store still names the old cut message, but the
    // saved state's cut moved back: the witness belongs to another one.
    let (mut restored, _, _, _, _) = fixture();
    restored.db = session.db.clone();
    restored.features.summarizer = true;
    restored.load_summaries();
    restored.restore(durable);
    assert_eq!(restored.cut, Some(1));
    *client.entries.lock().unwrap() = vec![text(1, "a"), text(2, "b2"), text(3, "c")];
    setup.newest = Some(cursor(&text(3, "c")));
    refuse_next_read(&client, "internal_error");
    let before = selects(&client).len();
    set_up(&mut restored, &client, &route, &setup, &settings).await;
    assert!(
        !selects(&client)[before..]
            .iter()
            .any(|select| matches!(select, Select::After { limit: Some(1), .. })),
        "the stand-in ran: {:?}",
        selects(&client)
    );
    assert!(restored.index.cut_anchor().is_none());
}

// ---- The anchored index ----

#[test]
fn an_anchored_index_extends_and_diverges_as_one_holding_the_cut_message() {
    let mut anchored = Index::anchored(2, "b".into());
    assert_eq!((anchored.start(), anchored.base()), (2, 3));
    assert_eq!(anchored.read_after(), Some(2));
    assert!(!anchored.ends_at(Some(&cursor(&text(2, "b")))));
    assert_eq!(
        anchored.extend(vec![text(3, "c"), text(4, "d")]),
        crate::index::Extend::Continued
    );
    assert!(anchored.ends_at(Some(&cursor(&text(4, "d")))));
    assert_eq!(
        anchored.extend(vec![text(4, "d"), text(5, "e")]),
        crate::index::Extend::Continued
    );
    assert_eq!(
        anchored.extend(vec![text(7, "g")]),
        crate::index::Extend::Gap
    );
    assert_eq!(
        anchored.extend(vec![text(4, "d2")]),
        crate::index::Extend::Diverged
    );
    // Another message at the cut message's ordinal diverges, as it would
    // from the real cut message.
    assert_eq!(
        anchored.extend(vec![text(2, "b2")]),
        crate::index::Extend::Diverged
    );
    assert!(anchored.cut_anchor().is_some());
    // The cut message itself takes the anchor's place.
    assert_eq!(
        anchored.extend(vec![text(2, "b")]),
        crate::index::Extend::Continued
    );
    assert!(anchored.cut_anchor().is_none());
    assert_eq!(anchored.base(), 2);
    assert_eq!(
        anchored
            .entries()
            .iter()
            .map(|e| e.mid.as_str())
            .collect::<Vec<_>>(),
        vec!["b", "c", "d", "e"]
    );
    assert_eq!(anchored.ordinal_of("b"), Some(2));

    // A change that reaches the cut message removes the anchor too.
    let mut anchored = Index::anchored(2, "b".into());
    anchored.extend(vec![text(3, "c")]);
    anchored.truncate(2);
    assert!(anchored.cut_anchor().is_none());
    assert_eq!((anchored.start(), anchored.entries().len()), (2, 0));
    // A cut past the cut message lets the anchor go.
    let mut anchored = Index::anchored(2, "b".into());
    anchored.extend(vec![text(3, "c"), text(4, "d")]);
    anchored.prune_before(3);
    assert!(anchored.cut_anchor().is_none());
    assert_eq!(anchored.base(), 3);
    // Content readers never see the anchor.
    let anchored = Index::anchored(2, "b".into());
    assert_eq!(anchored.ordinal_of("b"), None);
    assert!(anchored.at(2).is_none());
    assert!(anchored.cursor().is_none());
}

#[tokio::test(start_paused = true)]
async fn a_summary_after_the_cut_message_moves_the_cut_past_the_anchor() {
    let dir = scratch_dir("anchor-moves");
    let transcript = vec![
        text(1, "a"),
        text(2, "b"),
        text(3, "c"),
        text(4, "d"),
        text(5, "e"),
    ];
    let (mut session, _client, settings, _) =
        stood_in(dir.path(), &[(2, "b")], (2, "b", 3, "c"), transcript).await;
    // A summary now ends at "d", inside the window.
    session
        .db
        .as_ref()
        .unwrap()
        .with_connection(|conn| {
            conn.execute(
                "INSERT INTO compartments (session_id, sequence, start_message, end_message, start_message_id, end_message_id, title, content, p1, created_at, harness) VALUES ('s1', 2, 3, 4, 'c', 'd', 'kept', 'kept history', 'kept history', 1, 'mock')",
                [],
            )
            .map_err(|e| e.to_string())
        })
        .unwrap();
    session.load_summaries();
    let (ops, cut) = session.history_ops(&settings, false);
    assert_eq!(cut, Some(4));
    assert!(ops.contains(&EditOp::Cut {
        through: "d".into()
    }));
}

#[tokio::test(start_paused = true)]
async fn a_running_call_after_the_cut_message_keeps_the_cut_at_the_anchor() {
    let dir = scratch_dir("anchor-running");
    let call = crate::neutral::part(
        "call",
        Some(3),
        cortexkit_role_compaction::part::Seal::None,
        PartBody::Tool(cortexkit_role_compaction::part::ToolPart::new(
            "call",
            "bash",
            serde_json::json!({"command": "sleep"}),
            cortexkit_role_compaction::part::ToolStatus::Running,
        )),
    );
    let running = Entry::new(3, "c", Role::Assistant, 3, vec![call]);
    let transcript = vec![
        text(1, "a"),
        text(2, "b"),
        running,
        text(4, "d"),
        text(5, "e"),
    ];
    let (mut session, _client, settings, _) =
        stood_in(dir.path(), &[(2, "b")], (2, "b", 3, "c"), transcript).await;
    session
        .db
        .as_ref()
        .unwrap()
        .with_connection(|conn| {
            conn.execute(
                "INSERT INTO compartments (session_id, sequence, start_message, end_message, start_message_id, end_message_id, title, content, p1, created_at, harness) VALUES ('s1', 2, 3, 4, 'c', 'd', 'kept', 'kept history', 'kept history', 1, 'mock')",
                [],
            )
            .map_err(|e| e.to_string())
        })
        .unwrap();
    session.load_summaries();
    // The running call vetoes the move; the cut stays where the runner has it.
    let (ops, cut) = session.history_ops(&settings, false);
    assert_eq!(cut, Some(2));
    assert!(ops.contains(&EditOp::Cut {
        through: "b".into()
    }));
}

#[tokio::test(start_paused = true)]
async fn the_health_report_counts_chats_whose_reads_are_refused_for_over_ten_minutes() {
    let ten_minutes = std::time::Duration::from_secs(600);
    let reads = crate::health::RefusedReads::default();
    let chat = reads.register();
    let gone = reads.register();
    assert_eq!(reads.over(std::time::Duration::ZERO), None);
    chat.note(false);
    gone.note(false);
    // A chat that left memory is not counted.
    drop(gone);
    assert_eq!(reads.over(ten_minutes), None);
    tokio::time::advance(std::time::Duration::from_secs(601)).await;
    assert_eq!(reads.over(ten_minutes).map(|(count, _)| count), Some(1));
    let report = crate::health::Health {
        context_open: true,
        sessions_open: true,
        session_count: 1,
        refused_reads: reads.over(ten_minutes),
        dreamer_enabled: false,
        bus_connected: false,
        bus_unreachable: false,
        sharing: crate::replica::sharing::State::Disabled,
        settings_source: crate::config::SettingsSource::Unmanaged,
        join_history_conflict: None,
        #[cfg(feature = "memory-replica")]
        replica: None,
    }
    .report();
    let metrics = report.metrics.unwrap();
    let line = metrics["runner_reads_refused"].as_str().unwrap();
    assert!(
        line.starts_with("1 chat has had its runner refuse transcript reads for over ten minutes"),
        "{line}"
    );
    assert!(metrics["headline"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!("runner_reads_refused")));
    // A read that answers clears it.
    chat.note(true);
    assert_eq!(reads.over(ten_minutes), None);
}

#[tokio::test(start_paused = true)]
async fn no_message_after_the_cut_message_leaves_the_check_failed() {
    let dir = scratch_dir("stand-in-no-next");
    let (mut session, client, route, setup, settings) = restarted(
        dir.path(),
        &[(2, "b")],
        Some((2, "b", 3, "c")),
        vec![text(1, "a"), text(2, "b")],
    );
    refuse_next_read(&client, "internal_error");
    set_up(&mut session, &client, &route, &setup, &settings).await;
    assert!(session.index.cut_anchor().is_none());
    assert!(!session.index_ready);
}

#[tokio::test(start_paused = true)]
async fn a_refusal_after_the_newest_summary_answered_missing_is_not_stood_in() {
    let dir = scratch_dir("stand-in-after-missing");
    let transcript = vec![text(1, "a"), text(2, "b2"), text(3, "c"), text(4, "d")];
    let (mut session, client, route, setup, settings) = restarted(
        dir.path(),
        &[(1, "a"), (2, "b")],
        Some((2, "b", 3, "c")),
        transcript,
    );
    // "b" answers missing; the next read, of "a", is refused.
    client
        .pages
        .lock()
        .unwrap()
        .push_back(Ok(ReadPage::new(Vec::new(), {
            let mut head = Head::new();
            head.newest = setup.newest.clone();
            head
        })));
    refuse_next_read(&client, "internal_error");
    set_up(&mut session, &client, &route, &setup, &settings).await;
    assert!(
        !selects(&client)
            .iter()
            .any(|select| matches!(select, Select::After { limit: Some(1), .. })),
        "the stand-in ran: {:?}",
        selects(&client)
    );
    assert!(session.index.cut_anchor().is_none());
}

#[tokio::test(start_paused = true)]
async fn a_summary_without_its_end_id_gets_no_stand_in() {
    let dir = scratch_dir("stand-in-no-end-id");
    let (mut session, client, route, setup, settings) =
        restarted(dir.path(), &[(2, "")], Some((2, "", 3, "c")), abcd());
    // The check stops at the summary without an id; the index read from the
    // cut message is refused.
    refuse_next_read(&client, "internal_error");
    set_up(&mut session, &client, &route, &setup, &settings).await;
    assert!(session.index.cut_anchor().is_none());
    assert!(!session.index_ready);
}
