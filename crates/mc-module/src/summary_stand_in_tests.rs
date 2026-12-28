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
async fn restart_keeps_published_summaries_when_stamping_no_longer_renders() {
    use cortexkit_role_compaction::part::{Part, PartBody, ToolPart, ToolStatus};

    let dir = scratch_dir("restart-after-stamp-render-change");
    let stamp = |ordinal, mid| {
        Entry::new(
            ordinal,
            mid,
            Role::Assistant,
            ordinal,
            vec![Part::new(
                "stamp",
                PartBody::Tool(
                    ToolPart::new(
                        "stamp",
                        "ctx_reduce",
                        serde_json::json!({"drop":"1"}),
                        ToolStatus::Completed,
                    )
                    .with_output("Queued"),
                ),
            )],
        )
    };
    let transcript = vec![
        text(1, "a"),
        stamp(2, "b"),
        text(3, "c"),
        stamp(4, "d"),
        text(5, "e"),
    ];
    // Both published summaries end on a stamp, which the old chunk renderer
    // listed as a tool call. The runner still holds those exact entries.
    let (mut session, client, route, setup, settings) =
        restarted(dir.path(), &[(2, "b"), (4, "d")], None, transcript.clone());
    let published: Vec<_> = session.summaries.iter().cloned().collect();
    set_up(&mut session, &client, &route, &setup, &settings).await;

    let chunk = crate::summary::chunk::build_with(
        &transcript,
        15_000,
        crate::summary::chunk::Lines::PerMessage,
        session.counter(),
    )
    .unwrap();
    assert!(!chunk.input.contains("TC: ctx_reduce"), "{}", chunk.input);
    assert!(session.index_ready);
    assert_eq!(session.cut_ordinal(), Some(4));
    assert_eq!(
        session.summaries.iter().cloned().collect::<Vec<_>>(),
        published
    );
    assert_eq!(stored_ends(&session), [2, 4]);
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
        context_found_version: Some(i64::from(crate::context_db::SCHEMA_VERSION)),
        sessions_found_version: Some(crate::store::SCHEMA_VERSION),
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

// ---- Contradicted anchors, cut positions, witness coordinates, retry waits
// and the cost of a healthy ride ----

use cortexkit_role_compaction::view::{Edit, InsertAt, InsertedMessage};

#[tokio::test(start_paused = true)]
async fn review_contradicted_anchor_with_refused_check_builds_no_view() {
    let dir = scratch_dir("review-contradicted-anchor-refused-check");
    let (mut session, client, settings, setup) =
        stood_in(dir.path(), &[(2, "b")], (2, "b", 3, "c"), abcd()).await;
    // The ordinal read answers with another cut message. The subsequent read
    // of the summary's old end id is refused, so no real check answers.
    let mut head = Head::new();
    head.newest = setup.newest.clone();
    client
        .pages
        .lock()
        .unwrap()
        .push_back(Ok(ReadPage::new(vec![text(2, "b2")], head)));
    refuse_next_read(&client, "internal_error");
    tokio::time::advance(std::time::Duration::from_secs(10 * 60)).await;
    session
        .read_cut_message_again(&client, setup.newest.as_ref())
        .await;

    assert!(session.owed.check_unanswered);
    let (view, _) = session.build(&settings, None, false, None);
    assert!(
        view.is_none(),
        "a view used the old summaries after the runner contradicted their cut message: {view:?}"
    );
    assert!(!session.index_ready);
}

#[tokio::test(start_paused = true)]
async fn review_anchored_cut_is_placed_against_an_earlier_move_floor() {
    let dir = scratch_dir("review-anchor-move-floor");
    let (mut session, _client, settings, _) =
        stood_in(dir.path(), &[(2, "b")], (2, "b", 3, "c"), abcd()).await;
    let (view, _) = session.build(&settings, None, false, None);
    let view = view.expect("the anchored index builds a view before a move floor is set");
    assert!(view.edits.iter().any(|edit| edit.op
        == EditOp::Cut {
            through: "b".into()
        }));
    session.move_floor = Some(MoveFloor {
        ordinal: 1,
        mid: "a".into(),
    });
    assert_eq!(
        session.move_floor_breach(&view),
        None,
        "the cut at ordinal 2 is past the move floor at ordinal 1"
    );
}

#[tokio::test(start_paused = true)]
async fn review_placing_the_anchor_for_a_move_floor_needs_no_runner_read() {
    let dir = scratch_dir("review-anchor-place-without-read");
    let (session, client, _, _) = stood_in(dir.path(), &[(2, "b")], (2, "b", 3, "c"), abcd()).await;
    let before = client.reads.lock().unwrap().len();
    refuse_next_read(&client, "internal_error");
    assert!(matches!(
        session.place(&client, "b").await,
        move_floor::Placed::At(2)
    ));
    assert_eq!(client.reads.lock().unwrap().len(), before);
}

#[tokio::test(start_paused = true)]
async fn review_witness_cut_ordinal_is_checked_independently() {
    let dir = scratch_dir("review-witness-cut-ordinal-independent");
    let (mut session, client, route, setup, settings) =
        restarted(dir.path(), &[(2, "b")], Some((1, "b", 3, "c")), abcd());
    refuse_next_read(&client, "internal_error");
    let mut head = Head::new();
    head.newest = setup.newest.clone();
    client
        .pages
        .lock()
        .unwrap()
        .push_back(Ok(ReadPage::new(vec![text(3, "c")], head)));
    set_up(&mut session, &client, &route, &setup, &settings).await;
    assert!(!session.index_ready);
    assert!(session.index.cut_anchor().is_none());
}

#[tokio::test(start_paused = true)]
async fn review_witness_cut_id_is_checked_independently() {
    let dir = scratch_dir("review-witness-cut-id-independent");
    let (mut session, client, route, setup, settings) =
        restarted(dir.path(), &[(2, "b")], Some((2, "not-b", 3, "c")), abcd());
    refuse_next_read(&client, "internal_error");
    set_up(&mut session, &client, &route, &setup, &settings).await;
    assert!(!session.index_ready);
    assert!(session.index.cut_anchor().is_none());
}

#[tokio::test(start_paused = true)]
async fn review_stand_in_requires_the_witness_id_at_its_ordinal() {
    let dir = scratch_dir("review-stand-in-entry-ordinal-independent");
    let (mut session, client, route, setup, settings) =
        restarted(dir.path(), &[(2, "b")], Some((2, "b", 3, "c")), abcd());
    refuse_next_read(&client, "internal_error");
    let mut head = Head::new();
    head.newest = setup.newest.clone();
    client
        .pages
        .lock()
        .unwrap()
        .push_back(Ok(ReadPage::new(vec![text(4, "c")], head)));
    set_up(&mut session, &client, &route, &setup, &settings).await;
    assert!(!session.index_ready);
    assert!(session.index.cut_anchor().is_none());
}

#[tokio::test(start_paused = true)]
async fn review_a_refuted_witness_is_not_read_again() {
    let dir = scratch_dir("review-refuted-witness-not-retried");
    let (mut session, client, _, _, _) =
        restarted(dir.path(), &[(2, "b")], Some((2, "b", 3, "c")), abcd());
    let mut head = Head::new();
    head.newest = Some(cursor(&text(4, "d")));
    client
        .pages
        .lock()
        .unwrap()
        .push_back(Ok(ReadPage::new(vec![text(3, "c2")], head)));
    let error = refusal("internal_error", None);
    assert!(!session.stand_in(&client, &error).await);
    let before = selects(&client).len();
    assert!(!session.stand_in(&client, &error).await);
    assert_eq!(selects(&client).len(), before);
}

#[test]
fn review_anchor_construction_keeps_a_real_cut_index() {
    let dir = scratch_dir("review-anchor-keeps-real-cut");
    let mut session = ready_at_cut(dir.path());
    let before = session.index.entries().to_vec();
    session.anchor_cut_message();
    assert!(session.index.cut_anchor().is_none());
    assert_eq!(session.index.entries(), before);
}

#[tokio::test(start_paused = true)]
async fn review_anchor_recheck_rejects_its_id_at_another_ordinal() {
    let dir = scratch_dir("review-anchor-recheck-entry-ordinal");
    let (mut session, client, _, setup) =
        stood_in(dir.path(), &[(2, "b")], (2, "b", 3, "c"), abcd()).await;
    let mut head = Head::new();
    head.newest = setup.newest.clone();
    client
        .pages
        .lock()
        .unwrap()
        .push_back(Ok(ReadPage::new(vec![text(3, "b")], head)));
    let before = selects(&client).len();
    tokio::time::advance(std::time::Duration::from_secs(10 * 60)).await;
    session
        .read_cut_message_again(&client, setup.newest.as_ref())
        .await;
    assert!(
        selects(&client)[before..].iter().any(by_id("b")),
        "the wrong-ordinal answer must lead to the check by id"
    );
}

#[tokio::test(start_paused = true)]
async fn review_a_witness_with_a_noncontiguous_next_ordinal_is_rejected() {
    let dir = scratch_dir("review-witness-next-ordinal");
    let (mut session, client, route, setup, settings) =
        restarted(dir.path(), &[(2, "b")], Some((2, "b", 4, "d")), abcd());
    refuse_next_read(&client, "internal_error");
    // Even a bad runner page that skips to the witness's noncontiguous
    // ordinal must not make that witness usable.
    let mut head = Head::new();
    head.newest = setup.newest.clone();
    client
        .pages
        .lock()
        .unwrap()
        .push_back(Ok(ReadPage::new(vec![text(4, "d")], head)));
    set_up(&mut session, &client, &route, &setup, &settings).await;
    assert!(!session.index_ready);
    assert!(session.index.cut_anchor().is_none());
}

#[tokio::test(start_paused = true)]
async fn review_owed_check_uses_the_runners_shorter_retry_time() {
    let dir = scratch_dir("review-owed-runner-retry");
    let (mut session, client, route, setup, settings) =
        restarted(dir.path(), &[(2, "b")], Some((2, "b", 3, "c")), abcd());
    client
        .pages
        .lock()
        .unwrap()
        .push_back(Err(refusal("transient", Some(60_000))));
    set_up(&mut session, &client, &route, &setup, &settings).await;
    assert!(session.index.cut_anchor().is_some());
    let before = selects(&client).len();
    tokio::time::advance(std::time::Duration::from_secs(59)).await;
    session
        .read_cut_message_again(&client, setup.newest.as_ref())
        .await;
    assert_eq!(selects(&client).len(), before);
    tokio::time::advance(std::time::Duration::from_secs(1)).await;
    session
        .read_cut_message_again(&client, setup.newest.as_ref())
        .await;
    assert!(selects(&client)[before..].iter().any(after(1)));
}

#[tokio::test(start_paused = true)]
async fn review_owed_check_caps_the_runners_retry_time_at_ten_minutes() {
    let dir = scratch_dir("review-owed-retry-cap");
    let (mut session, client, route, setup, settings) =
        restarted(dir.path(), &[(2, "b")], Some((2, "b", 3, "c")), abcd());
    client
        .pages
        .lock()
        .unwrap()
        .push_back(Err(refusal("transient", Some(20 * 60_000))));
    set_up(&mut session, &client, &route, &setup, &settings).await;
    assert!(session.index.cut_anchor().is_some());
    let before = selects(&client).len();
    tokio::time::advance(std::time::Duration::from_secs(10 * 60)).await;
    session
        .read_cut_message_again(&client, setup.newest.as_ref())
        .await;
    assert!(selects(&client)[before..].iter().any(after(1)));
}

#[tokio::test(start_paused = true)]
async fn review_anchor_does_not_run_the_owed_by_id_check_before_its_wait() {
    let dir = scratch_dir("review-no-early-owed-by-id");
    let (mut session, client, _, _) =
        stood_in(dir.path(), &[(2, "b")], (2, "b", 3, "c"), abcd()).await;
    let before = selects(&client).len();
    session.settle_owed_check(&client, None).await;
    assert_eq!(selects(&client).len(), before);
    assert!(session.owed.check_unanswered);
}

#[test]
fn review_pruning_to_an_anchor_keeps_it_and_pruning_past_it_marks_changes() {
    let mut index = Index::anchored(2, "b".into());
    assert_eq!(index.extend(vec![text(3, "c")]), Extend::Continued);
    let _ = index.app_changes();
    let _ = index.summary_changes();
    assert_eq!(index.prune_before(2), Vec::new());
    assert!(index.cut_anchor().is_some());
    assert_eq!((index.start(), index.base()), (2, 3));

    let _ = index.prune_before(3);
    assert!(index.cut_anchor().is_none());
    assert_eq!(index.base(), 3);
    let (_, _, truncated, pruned) = index.app_changes();
    assert_eq!(truncated, None);
    assert_eq!(pruned, Some(3));
    assert_eq!(index.summary_changes().1, Some(3));
}

#[tokio::test(start_paused = true)]
async fn review_before_ride_retries_the_anchor_after_its_wait() {
    let dir = scratch_dir("review-before-ride-anchor-retry");
    let (mut session, client, _, _) =
        stood_in(dir.path(), &[(2, "b")], (2, "b", 3, "c"), abcd()).await;
    let ride = RideRequest::new(Vec::new(), 1_000, session.conditions.clone());
    let before = selects(&client).len();
    tokio::time::advance(std::time::Duration::from_secs(10 * 60 - 1)).await;
    session.before_ride(&client, &ride).await;
    assert_eq!(selects(&client).len(), before);
    tokio::time::advance(std::time::Duration::from_secs(1)).await;
    session.before_ride(&client, &ride).await;
    assert!(selects(&client)[before..].iter().any(after(1)));
    assert!(session.index.cut_anchor().is_none());
    assert!(!session.owed.check_unanswered);
}

#[tokio::test(start_paused = true)]
async fn review_a_second_refusal_on_a_ride_waits_and_then_answers() {
    let dir = scratch_dir("review-before-ride-second-refusal");
    let (mut session, client, _, _) =
        stood_in(dir.path(), &[(2, "b")], (2, "b", 3, "c"), abcd()).await;
    let ride = RideRequest::new(Vec::new(), 1_000, session.conditions.clone());
    tokio::time::advance(std::time::Duration::from_secs(10 * 60)).await;
    client
        .pages
        .lock()
        .unwrap()
        .push_back(Err(refusal("transient", Some(60_000))));
    session.before_ride(&client, &ride).await;
    assert!(session.index.cut_anchor().is_some());
    assert!(session.owed.check_unanswered);
    let before = selects(&client).len();
    tokio::time::advance(std::time::Duration::from_secs(59)).await;
    session.before_ride(&client, &ride).await;
    assert_eq!(selects(&client).len(), before);
    tokio::time::advance(std::time::Duration::from_secs(1)).await;
    session.before_ride(&client, &ride).await;
    assert!(session.index.cut_anchor().is_none());
    assert!(!session.owed.check_unanswered);
}

#[test]
fn review_an_empty_anchor_never_ends_at_an_empty_transcript() {
    let index = Index::anchored(2, "b".into());
    assert!(!index.ends_at(None));
}

#[test]
fn review_a_carried_cut_through_an_anchor_survives_the_next_view() {
    let anchor = crate::index::CutAnchor {
        ordinal: 2,
        mid: "b".into(),
    };
    let previous = View::seal(
        1,
        vec![Edit::new(
            1,
            EditOp::Cut {
                through: "b".into(),
            },
        )],
    );
    let insert = EditOp::Insert {
        at: InsertAt::Start,
        message: InsertedMessage::new("history", Role::User, vec!["kept history".into()]),
    };
    let rules = ProviderRules::new(SignedParts::None, EditCost::Suffix);
    let next = crate::view_builder::next_view_cached(
        Some(&previous),
        &[text(3, "c")],
        vec![insert],
        crate::view_builder::ViewPolicy {
            rules: &rules,
            version: 2,
            built_through: None,
            new_signed: None,
            signed_floor: None,
            cut_anchor: Some(&anchor),
            force: false,
        },
        |_| false,
        &mut crate::view_builder::ValidationCache::default(),
    )
    .unwrap()
    .expect("the insert makes a new view");
    assert!(next.edits.iter().any(|edit| edit.op
        == EditOp::Cut {
            through: "b".into()
        }));
}

#[tokio::test(start_paused = true)]
async fn review_refused_revert_walk_moves_the_cut_back_to_the_summaries_left() {
    let dir = scratch_dir("review-refused-revert-cut");
    let (mut session, client, route, setup, settings) =
        restarted(dir.path(), &[(1, "a"), (2, "b")], None, abcd());
    set_up(&mut session, &client, &route, &setup, &settings).await;
    assert!(session.index_ready);
    refuse_next_read(&client, "internal_error");
    let mut request = notice(&session, 1, setup.newest.clone());
    request
        .events
        .push(Event::TranscriptChanged { from_ordinal: 2 });
    session.notice(&client, &settings, request).await;
    assert_eq!(session.summaries.len(), 1);
    assert_eq!(session.cut, Some(1));
    assert_eq!(session.index.start(), 1);
}

#[tokio::test(start_paused = true)]
async fn review_healthy_published_summary_and_cut_moving_ride_save_once() {
    let dir = scratch_dir("review-healthy-publish-ride-cost");
    let (mut session, client, route, mut setup, settings) = fixture();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        conn.execute("INSERT INTO compartments (session_id, sequence, start_message, end_message, start_message_id, end_message_id, title, content, p1, created_at, harness) VALUES ('s1', 1, 1, 2, 'a', 'b', 't', 'c', 'c', 1, 'mock')", [])
            .map_err(|e| e.to_string())
    })
    .unwrap();
    session.db = Some(Arc::new(db));
    session.features.summarizer = true;
    session.load_summaries();
    session.cut = Some(2);
    session.index = Index::starting_at(2);
    let store = Arc::new(crate::store::Store::open(&dir.path().join("sessions.db")).unwrap());
    session.set_store(Some(store.clone()));
    let entries = vec![text(1, "a"), text(2, "b"), text(3, "c"), text(4, "d")];
    setup.newest = entries.last().map(cursor);
    *client.entries.lock().unwrap() = entries;
    let features = session.features;
    session
        .setup(&client, &settings, &route, &setup, features)
        .await;

    fn end_job(
        session: &mut Session,
        store: &crate::store::Store,
        saved: &mut Option<crate::store::Durable>,
        saves: &mut u64,
    ) {
        session.refresh_witness();
        let durable = session.durable();
        if saved.as_ref() != Some(&durable) {
            store.save(session.key(), &durable).unwrap();
            *saves += 1;
            *saved = Some(durable);
        }
    }

    let (mut saved, mut saves) = (None, 0);
    end_job(&mut session, &store, &mut saved, &mut saves);
    for (seq, ordinal) in (5..15).enumerate() {
        let entry = text(ordinal, &format!("n{ordinal}"));
        client.entries.lock().unwrap().push(entry.clone());
        let mut request = notice(&session, seq as u64 + 1, Some(cursor(&entry)));
        request.entries = vec![entry];
        session.notice(&client, &settings, request).await;
        end_job(&mut session, &store, &mut saved, &mut saves);
    }

    session.begin_summary(&settings, 3, 8, false, false);
    let compartment = serde_json::from_value(serde_json::json!({
        "sequence": 2, "start_message": 3, "end_message": 8,
        "start_message_id": "c", "end_message_id": "n8",
        "title": "Work", "content": "Work done", "p1": "Work done"
    }))
    .unwrap();
    let result = crate::summary::run::Summarized {
        telemetry: None,
        validated: crate::summary::validate::ValidatedChunk {
            compartments: vec![compartment],
            ..Default::default()
        },
        source: crate::summary::run::PublicationSource::new(3, 8, session.index.entries()),
        publication: None,
        continuation: None,
    };
    let _ = session
        .summary_finished(&client, &settings, Ok(Some(result)), 100)
        .await;
    end_job(&mut session, &store, &mut saved, &mut saves);
    assert_eq!(session.summaries.len(), 2, "the second summary published");
    assert_eq!(
        session.cut,
        Some(2),
        "publication alone does not move the cut"
    );

    let ride = RideRequest::new(
        vec![RideCause::OverLimit],
        1_000,
        session.conditions.clone(),
    );
    session.before_ride(&client, &ride).await;
    let view = session.ride(&settings, &ride);
    assert!(view.is_some(), "the over-limit ride offers a view");
    assert_eq!(session.cut, Some(8), "the offered view moves the cut");

    // The worker's ride save, then its common end-of-job refresh and save,
    // in the worker's order. Count only changed durable states.
    let before_ride_saves = saves;
    let durable = session.durable_with_witness();
    if saved.as_ref() != Some(&durable) {
        store.save(session.key(), &durable).unwrap();
        saves += 1;
        saved = Some(durable);
    }
    end_job(&mut session, &store, &mut saved, &mut saves);
    let context_changes = session
        .db
        .as_ref()
        .unwrap()
        .with_connection(|conn| conn.total_changes());
    println!(
        "REVIEW_HEALTHY_COUNTS reads={} applied_view_reads={} views_offered={} sends={} total_saves={} ride_saves={} context_db_row_changes={} summaries={} cut={:?}",
        client.reads.lock().unwrap().len(),
        *client.applied_view_reads.lock().unwrap(),
        client.offered.lock().unwrap().len(),
        client.sent.lock().unwrap().len(),
        saves,
        saves - before_ride_saves,
        context_changes,
        session.summaries.len(),
        session.cut,
    );
    assert_eq!(
        saves - before_ride_saves,
        1,
        "a cut-moving ride should save its final cut and witness together once"
    );
}

// ---- Evidence against the cut message, cut positions and guards ----

/// Queue the runner's answer to the next read: `entries`, with `newest` as
/// its newest entry.
fn push_answer(client: &Client, entries: Vec<Entry>, newest: Option<Cursor>) {
    let mut head = Head::new();
    head.newest = newest;
    client
        .pages
        .lock()
        .unwrap()
        .push_back(Ok(ReadPage::new(entries, head)));
}

/// The stand-in's reads (one entry after the cut message, at 2 in these
/// tests) since read `from`.
fn inside_reads(client: &Client, from: usize) -> usize {
    selects(client)[from..]
        .iter()
        .filter(|select| {
            matches!(
                select,
                Select::After {
                    after_ordinal: Some(2),
                    limit: Some(1)
                }
            )
        })
        .count()
}

fn cut_view(through: &str) -> View {
    View::seal(
        1,
        vec![Edit::new(
            1,
            EditOp::Cut {
                through: through.into(),
            },
        )],
    )
}

#[tokio::test(start_paused = true)]
async fn a_notice_with_another_cut_message_ends_the_anchor_and_a_refused_rebuild_builds_no_view() {
    let dir = scratch_dir("notice-contradicts-anchor");
    let (mut session, client, settings, setup) =
        stood_in(dir.path(), &[(2, "b")], (2, "b", 3, "c"), abcd()).await;
    // The runner's notice carries another message at the cut message's
    // ordinal; reading the index again from the cut is refused.
    let mut request = notice(&session, 1, setup.newest.clone());
    request.entries = vec![text(2, "b2")];
    refuse_next_read(&client, "internal_error");
    let before = selects(&client).len();
    session.notice(&client, &settings, request).await;

    assert!(session.index.cut_anchor().is_none());
    assert!(!session.index_ready);
    assert!(session.owed.check_unanswered);
    assert_eq!(inside_reads(&client, before), 0, "{:?}", selects(&client));
    let (view, _) = session.build(&settings, None, false, None);
    assert!(
        view.is_none(),
        "a view used the old summaries after a notice contradicted their cut message: {view:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn after_the_anchor_is_contradicted_an_answered_whole_check_and_a_refused_cut_read_build_no_view(
) {
    let dir = scratch_dir("contradicted-anchor-whole-check");
    let (mut session, client, route, setup, settings) = restarted(
        dir.path(),
        &[(2, "b"), (3, "c")],
        Some((2, "b", 3, "c")),
        abcd(),
    );
    session.cut = Some(2);
    session.index = Index::starting_at(2);
    // The check reads "c" inside the window and answers; the index read from
    // the cut message is refused, and the stand-in passes.
    push_answer(&client, vec![text(3, "c")], setup.newest.clone());
    refuse_next_read(&client, "internal_error");
    set_up(&mut session, &client, &route, &setup, &settings).await;
    assert!(session.index.cut_anchor().is_some());
    assert!(session.index_ready);

    // After the wait the cut message reads as another one. The check by id
    // answers whole; reading the index again from the cut is refused.
    push_answer(&client, vec![text(2, "b2")], setup.newest.clone());
    push_answer(&client, vec![text(3, "c")], setup.newest.clone());
    refuse_next_read(&client, "internal_error");
    let before = selects(&client).len();
    tokio::time::advance(std::time::Duration::from_secs(10 * 60)).await;
    session
        .read_cut_message_again(&client, setup.newest.as_ref())
        .await;

    let reads = selects(&client)[before..].to_vec();
    assert!(after(1)(&reads[0]), "{reads:?}");
    assert!(by_id("c")(&reads[1]), "the check by id ran: {reads:?}");
    assert!(
        reads.iter().skip(2).any(after(1)),
        "the index was not read again from the cut after the check answered: {reads:?}"
    );
    assert!(!session.owed.check_unanswered, "the check answered");
    assert!(session.index.cut_anchor().is_none());
    assert!(!session.index_ready);
    assert_eq!(inside_reads(&client, before), 0, "{reads:?}");
    let (view, _) = session.build(&settings, None, false, None);
    assert!(view.is_none(), "{view:?}");
}

/// The session after a restart whose runner showed another message at the
/// cut message's ordinal while no anchor stood: Setup's check and the
/// stand-in's read were refused, then a notice read the index from the cut
/// (another message there) and the check by id that followed was refused.
async fn contradicted_without_anchor(
    dir: &std::path::Path,
) -> (Session, Client, Route, SetupRequest, Settings) {
    let transcript = vec![text(1, "a"), text(2, "b2"), text(3, "c"), text(4, "d")];
    let (mut session, client, route, setup, settings) =
        restarted(dir, &[(2, "b")], Some((2, "b", 3, "c")), transcript.clone());
    // After a restart ck-mc reads the runner's view back before building.
    session.latest_unknown = true;
    refuse_next_read(&client, "internal_error");
    refuse_next_read(&client, "internal_error");
    set_up(&mut session, &client, &route, &setup, &settings).await;
    assert!(!session.index_ready);
    assert!(session.index.cut_anchor().is_none());

    push_answer(&client, transcript[1..].to_vec(), setup.newest.clone());
    refuse_next_read(&client, "internal_error");
    let request = notice(&session, 1, setup.newest.clone());
    session.notice(&client, &settings, request).await;
    assert!(
        selects(&client).iter().any(by_id("b")),
        "{:?}",
        selects(&client)
    );
    assert!(!session.index_ready);
    (session, client, route, setup, settings)
}

#[tokio::test(start_paused = true)]
async fn another_cut_message_shown_without_an_anchor_ends_the_stand_in() {
    let dir = scratch_dir("contradiction-without-anchor");
    let (mut session, client, _, setup, settings) = contradicted_without_anchor(dir.path()).await;
    // A later notice: the read from the cut is refused. Nothing stands in.
    let before = selects(&client).len();
    refuse_next_read(&client, "internal_error");
    let request = notice(&session, 2, setup.newest.clone());
    session.notice(&client, &settings, request).await;
    assert_eq!(inside_reads(&client, before), 0, "{:?}", selects(&client));
    assert!(session.index.cut_anchor().is_none());
    assert!(!session.index_ready);
    let (view, _) = session.build(&settings, None, false, None);
    assert!(view.is_none(), "{view:?}");
}

#[tokio::test(start_paused = true)]
async fn after_another_cut_message_was_shown_a_restart_finds_no_witness_to_stand_in() {
    let dir = scratch_dir("contradiction-restart");
    let (session, client, route, mut setup, settings) =
        contradicted_without_anchor(dir.path()).await;
    let durable = session.durable();
    assert_eq!(durable.summary_witness, None, "the saved witness stayed");

    // A restart on that saved state, while the runner again refuses the
    // check's read of the cut message: no read inside the window.
    let (mut restored, _, _, _, _) = fixture();
    restored.db = session.db.clone();
    restored.features.summarizer = true;
    restored.load_summaries();
    restored.restore(durable);
    *client.entries.lock().unwrap() = abcd();
    setup.newest = Some(cursor(&text(4, "d")));
    refuse_next_read(&client, "internal_error");
    let before = selects(&client).len();
    set_up(&mut restored, &client, &route, &setup, &settings).await;
    assert_eq!(inside_reads(&client, before), 0, "{:?}", selects(&client));
    assert!(restored.index.cut_anchor().is_none());
    assert!(!restored.index_ready);
}

#[tokio::test(start_paused = true)]
async fn a_notice_whose_transcript_ends_before_the_cut_message_ends_the_stand_in() {
    let dir = scratch_dir("notice-ends-before-cut");
    let (mut session, client, route, setup, settings) =
        restarted(dir.path(), &[(2, "b")], Some((2, "b", 3, "c")), abcd());
    refuse_next_read(&client, "internal_error");
    refuse_next_read(&client, "internal_error");
    set_up(&mut session, &client, &route, &setup, &settings).await;
    assert!(!session.index_ready);
    // The runner's notice says its transcript ends at "a", before the cut
    // message; the read from the cut is refused.
    refuse_next_read(&client, "internal_error");
    let before = selects(&client).len();
    let request = notice(&session, 1, Some(cursor(&text(1, "a"))));
    session.notice(&client, &settings, request).await;
    assert_eq!(inside_reads(&client, before), 0, "{:?}", selects(&client));
    assert!(session.index.cut_anchor().is_none());
    assert_eq!(session.durable().summary_witness, None);
}

#[tokio::test(start_paused = true)]
async fn a_contradicted_older_cut_message_leaves_the_stand_in_for_a_newer_one() {
    let dir = scratch_dir("contradiction-newer-cut");
    let transcript = vec![
        text(1, "a"),
        text(2, "b"),
        text(3, "c"),
        text(4, "d"),
        text(5, "e"),
        text(6, "f"),
    ];
    let (mut session, client, route, setup, settings) = restarted(
        dir.path(),
        &[(2, "b"), (4, "d")],
        Some((4, "d", 5, "e")),
        transcript,
    );
    // Earlier in this process the runner showed another message where "b",
    // then the cut message, was. The cut has since moved to "d", whose
    // witness was written from a ready index.
    session.owed.ended = Some(crate::session::stand_in::Ended {
        cut_ordinal: 2,
        cut_mid: "b".into(),
        checked: false,
    });
    refuse_next_read(&client, "internal_error");
    set_up(&mut session, &client, &route, &setup, &settings).await;
    assert_eq!(
        session.index.cut_anchor(),
        Some(&crate::index::CutAnchor {
            ordinal: 4,
            mid: "d".into()
        })
    );
    assert!(session.index_ready);
}

#[tokio::test(start_paused = true)]
async fn a_saved_view_cutting_at_the_anchor_is_offered_again_without_a_runner_read() {
    let dir = scratch_dir("reoffer-anchor-cut");
    let (mut session, client, _, _) =
        stood_in(dir.path(), &[(2, "b")], (2, "b", 3, "c"), abcd()).await;
    session.move_floor = Some(MoveFloor {
        ordinal: 1,
        mid: "a".into(),
    });
    let view = cut_view("b");
    session.accept(view.clone());
    let before = selects(&client).len();
    session
        .offer_unconfirmed_again(&client, StatedView::Older)
        .await;
    assert_eq!(selects(&client).len(), before, "{:?}", selects(&client));
    assert_eq!(client.offered.lock().unwrap().clone(), vec![view]);
}

#[tokio::test(start_paused = true)]
async fn a_runner_refusing_ck_mc_as_its_provider_starts_no_stand_in_read() {
    let dir = scratch_dir("stand-in-not-permitted");
    let (mut session, client, route, setup, settings) = restarted(
        dir.path(),
        &[(2, "b"), (3, "c")],
        Some((2, "b", 3, "c")),
        abcd(),
    );
    session.cut = Some(2);
    session.index = Index::starting_at(2);
    push_answer(&client, vec![text(3, "c")], setup.newest.clone());
    refuse_next_read(
        &client,
        cortexkit_role_compaction::wire::codes::COMPACTION_NOT_PERMITTED,
    );
    set_up(&mut session, &client, &route, &setup, &settings).await;
    assert!(session.suspended);
    assert_eq!(inside_reads(&client, 0), 0, "{:?}", selects(&client));
    assert!(session.index.cut_anchor().is_none());
    assert!(!session.index_ready);
}

#[tokio::test(start_paused = true)]
async fn setup_goes_no_further_when_the_owed_check_after_its_read_is_refused() {
    let dir = scratch_dir("setup-owed-check-refused");
    let transcript = vec![text(1, "a"), text(2, "b2"), text(3, "c"), text(4, "d")];
    let (mut session, client, route, setup, settings) =
        restarted(dir.path(), &[(2, "b")], Some((2, "b", 3, "c")), transcript);
    session.latest_unknown = true;
    // The check's read of "b" is refused and the stand-in passes; the first
    // index page after the cut message ends short of the runner's newest
    // entry, so the index is read again from the cut, with another message
    // there; the check by id that follows is refused.
    refuse_next_read(&client, "internal_error");
    push_answer(&client, vec![text(3, "c")], setup.newest.clone());
    push_answer(&client, vec![text(3, "c")], setup.newest.clone());
    push_answer(
        &client,
        vec![text(2, "b2"), text(3, "c"), text(4, "d")],
        setup.newest.clone(),
    );
    refuse_next_read(&client, "internal_error");
    set_up(&mut session, &client, &route, &setup, &settings).await;
    assert_eq!(
        selects(&client).iter().filter(|s| by_id("b")(s)).count(),
        2,
        "{:?}",
        selects(&client)
    );
    assert!(!session.index_ready);
    // The request names no applied view, so going on Setup would take "none"
    // as the runner's view without a read; it stays unknown instead.
    assert!(
        session.latest_unknown,
        "Setup went on to take the runner's view while the check is owed"
    );
    assert_eq!(*client.applied_view_reads.lock().unwrap(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_notice_whose_cut_read_holds_the_chat_takes_nothing_else() {
    let dir = scratch_dir("notice-held-by-cut-read");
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
    *client.entries.lock().unwrap() = vec![
        text(1, "a2"),
        text(2, "b2"),
        text(3, "c2"),
        text(4, "d2"),
        text(5, "e"),
        text(6, "f"),
    ];
    let seq = session.seq;
    tokio::time::advance(std::time::Duration::from_secs(10 * 60)).await;
    let request = notice(&session, seq + 1, setup.newest.clone());
    session.notice(&client, &settings, request).await;
    assert!(session.transcript_behind.is_some());
    assert_eq!(session.seq, seq, "the held session took the notice");
}

#[tokio::test(start_paused = true)]
async fn a_notice_goes_no_further_when_the_owed_check_after_its_read_is_refused() {
    let dir = scratch_dir("notice-owed-check-refused");
    let (session, client, _, _, _) = contradicted_without_anchor(dir.path()).await;
    assert!(!session.index_ready);
    assert_eq!(
        *client.applied_view_reads.lock().unwrap(),
        0,
        "the notice went on to read the runner's view while the check is owed"
    );
}

#[tokio::test(start_paused = true)]
async fn adopting_a_runner_view_that_cuts_at_the_anchor_reads_nothing() {
    let dir = scratch_dir("adopt-anchor-cut");
    let (mut session, client, _, _) =
        stood_in(dir.path(), &[(2, "b")], (2, "b", 3, "c"), abcd()).await;
    let before = selects(&client).len();
    let view = cut_view("b");
    let mut answer = AppliedViewAnswer::new();
    answer.view = Some(view.clone());
    session.install_applied_view(&client, answer).await;
    assert_eq!(selects(&client).len(), before, "{:?}", selects(&client));
    assert!(session.index.cut_anchor().is_some());
    assert!(session.index_ready);
    assert_eq!(session.cut, Some(2));
    assert_eq!(session.latest.as_ref(), Some(&view));
}

#[tokio::test(start_paused = true)]
async fn applying_a_cut_held_only_by_its_anchor_places_it_at_the_anchor() {
    let dir = scratch_dir("apply-anchor-cut");
    let (mut session, _client, _, _) =
        stood_in(dir.path(), &[(2, "b")], (2, "b", 3, "c"), abcd()).await;
    // The known cut does not name the anchored message (as when an
    // unconfirmed view is rewound to a move floor past it), and the view
    // the runner applies cuts through it.
    session.cut = None;
    session.apply_cut(&cut_view("b"));
    assert_eq!(session.cut, Some(2));
    assert!(session.index.cut_anchor().is_some());
}
