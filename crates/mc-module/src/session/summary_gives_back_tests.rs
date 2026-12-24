//! A run near the execute threshold starts only when its range gives back at
//! least 2% of the usable window: the tokens the current view still serves of
//! the messages the summary's cut would remove.
//!
//! The chats here have a 1,000,000 token window and a 65% threshold, so 2% is
//! 20,000 tokens and the protected tail at the threshold 68,250. A step of
//! [`STEP`] tokens is a tool call whose input holds them all, so its lines
//! are short and only usage can start a run.

use super::*;
use crate::summary::drain;
use crate::summary::trigger;
use cortexkit_role_compaction::part::{ToolPart, ToolStatus};
use cortexkit_role_compaction::tokens::PartTokens;
use cortexkit_role_compaction::view::Edit;

const NOW: u64 = 1_800_000_000_000;
const STEP: u64 = 5_000;
/// The newest steps of [`STEP`] tokens that fill the protected tail at the
/// threshold.
const TAIL: u64 = 14;
const AT_THRESHOLD: u64 = 650_000;
const BELOW_THRESHOLD: u64 = 640_000;

fn call(ordinal: u64, input: u64, output: u64) -> Entry {
    let mut tool = ToolPart::new(
        format!("c{ordinal}"),
        "bash",
        serde_json::json!({"command": "ls"}),
        ToolStatus::Completed,
    );
    tool.output_bytes = Some(output * 4);
    let mut part = Part::new("p", PartBody::Tool(tool));
    part.tag = Some(ordinal);
    part.tokens = Some(PartTokens::tool(input, output));
    Entry::new(
        ordinal,
        format!("m{ordinal}"),
        Role::Assistant,
        NOW,
        vec![part],
    )
}

fn prompt(ordinal: u64) -> Entry {
    let mut entry = text(ordinal, "Do the whole long task.");
    entry.written_at = NOW;
    entry.mid = format!("m{ordinal}");
    entry.parts[0].tokens = Some(PartTokens::count(6));
    entry
}

/// `history` followed by a protected tail that fills up at the threshold.
fn with_tail(mut history: Vec<Entry>) -> Vec<Entry> {
    let next = history.last().map_or(1, |entry| entry.ordinal + 1);
    history.extend((next..next + TAIL).map(|n| call(n, STEP, 0)));
    history
}

fn steps(count: u64) -> Vec<Entry> {
    (1..=count).map(|n| call(n, STEP, 0)).collect()
}

fn chat(entries: Vec<Entry>) -> (Session, Client, Settings) {
    let (mut session, client, _, _, mut settings) = fixture();
    settings.memory_enabled = false;
    session.preset = crate::catalog::Preset::Head;
    session.features = crate::preset::features("head").unwrap();
    session.conditions.context_window = 1_000_000;
    session.conditions.output_reserve = 0;
    session.conditions.last_prompt_tokens = Some(AT_THRESHOLD);
    session.head_stale = false;
    session.index_ready = true;
    *client.entries.lock().unwrap() = entries.clone();
    session.index.extend_counted(entries, Some("family"));
    (session, client, settings)
}

fn grow(session: &mut Session, entry: Entry) {
    session.index.extend_counted([entry], Some("family"));
}

fn show(session: &mut Session, ops: Vec<EditOp>) {
    session.version = 1;
    session.latest = Some(View::seal(
        1,
        ops.into_iter().map(|op| Edit::new(1, op)).collect(),
    ));
}

fn drop_part(ordinal: u64) -> EditOp {
    EditOp::Drop {
        mid: format!("m{ordinal}"),
        part: Some("p".into()),
    }
}

fn summarized(session: &mut Session, start: u64, end: u64) {
    session.summaries.push(StoredCompartment {
        sequence: session.summaries.len() as i64 + 1,
        start_message: start as i64,
        end_message: end as i64,
        start_message_id: format!("m{start}"),
        end_message_id: format!("m{end}"),
        title: "Earlier work".into(),
        content: "Earlier work.".into(),
        ..Default::default()
    });
}

/// What the ten-minute window allows at the threshold.
fn quota(session: &Session, settings: &Settings) -> u64 {
    let threshold = settings.execute_threshold_percentage;
    let window = pass::usable_window(&session.conditions);
    drain::window_budget(
        threshold,
        (window as f64 * threshold / 100.0).round() as u64,
        trigger::per_run_cap(window, threshold, threshold),
    )
}

/// Leave `tokens` of the current window's quota.
fn leave_quota(session: &mut Session, settings: &Settings, tokens: u64) {
    session.drain.window_started_at = session.clock();
    session.drain.spent = quota(session, settings) - tokens;
}

/// One pass that starts no run, and leaves nothing behind as if one had.
fn holds_back(session: &mut Session, settings: &Settings, why: &str) {
    session.no_progress = Some(("an older message".into(), false));
    let before = (session.drain.clone(), session.no_progress.clone());
    let (pass, log) = crate::test_log::logged(|| session.decide_notice(settings));
    assert!(pass.summary.is_none(), "a run started: {:?}", pass.summary);
    assert!(pass.rebuild, "no summary can come, so the pass may rebuild");
    assert_eq!(log.matches("no summary started").count(), 1, "{log}");
    assert!(log.contains(why), "{why:?} is not in {log}");
    assert_eq!(
        (session.drain.clone(), session.no_progress.clone()),
        before,
        "a run that did not start counts for neither the quota nor the wait for new history"
    );
    assert!(session.reservation.is_none() && !session.summarizing);
}

fn starts(session: &mut Session, settings: &Settings) -> run::Request {
    let pass = session.decide_notice(settings);
    let request = pass.summary.expect("a run starts");
    assert_eq!(request.trigger, Some("proactive"));
    assert!(!pass.rebuild, "the rebuild waits for the summary");
    request
}

#[test]
fn a_run_near_the_threshold_waits_until_its_range_gives_back_two_percent() {
    let (mut session, _, settings) = chat(with_tail(steps(1)));
    for waiting in [2, 3] {
        grow(&mut session, call(TAIL + waiting, STEP, 0));
        holds_back(
            &mut session,
            &settings,
            &format!(
                "the range gives back {} tokens, below 20000",
                waiting * STEP
            ),
        );
    }
    grow(&mut session, call(TAIL + 4, STEP, 0));
    let request = starts(&mut session, &settings);
    assert_eq!(
        (request.from, request.until),
        (1, 5),
        "the run reads everything that waited, from the first message on"
    );
}

/// Only what the next request still carries counts: output that is still
/// sent, but not output an earlier view dropped or replaced.
#[test]
fn a_range_gives_back_only_what_the_view_still_serves() {
    let history = || with_tail((1..=4).map(|n| call(n, 100, 10_000)).collect());
    let placeholder = |n: u64| EditOp::Replace {
        mid: format!("m{n}"),
        part: "p".into(),
        field: "output".into(),
        value: format!("[dropped §{n}§]").into(),
        expect: String::new().into(),
    };
    let weighed = |session: &Session| session.served_tokens_in(1, 5, u64::MAX);

    let (mut session, _, settings) = chat(history());
    assert_eq!(weighed(&session), 40_400);
    let request = starts(&mut session, &settings);
    assert_eq!((request.from, request.until), (1, 5));

    let (mut session, _, settings) = chat(history());
    show(&mut session, (1..=3).map(drop_part).collect());
    assert_eq!(weighed(&session), 10_100);
    holds_back(
        &mut session,
        &settings,
        "the range gives back 10100 tokens, below 20000",
    );

    let (mut session, _, _) = chat(history());
    let mid = |n: u64| format!("m{n}");
    show(
        &mut session,
        (1..=3)
            .map(|n| EditOp::Drop {
                mid: mid(n),
                part: None,
            })
            .collect(),
    );
    assert_eq!(weighed(&session), 10_100);

    // A replaced output costs its placeholder, and the calls stay.
    let (mut session, _, settings) = chat(history());
    show(&mut session, (1..=3).map(placeholder).collect());
    let served = weighed(&session);
    assert!((10_401..10_500).contains(&served), "{served}");
    holds_back(
        &mut session,
        &settings,
        &format!("the range gives back {served} tokens, below 20000"),
    );

    // The range's own weight agrees with the sizes of the whole request.
    show(
        &mut session,
        vec![placeholder(1), drop_part(2), placeholder(8)],
    );
    let ops: Vec<EditOp> = session
        .latest
        .iter()
        .flat_map(|view| &view.edits)
        .map(|edit| edit.op.clone())
        .collect();
    let (costs, _) = session.served_costs_with(&ops, session.count_served_text());
    for (from, until) in [(1, 5), (2, 9), (1, 19)] {
        let whole: u64 = (from..until).map(|n| costs[&(mid(n), "p".into())]).sum();
        assert_eq!(session.served_tokens_in(from, until, u64::MAX), whole);
    }

    // What the view already cut is in no request.
    show(&mut session, vec![EditOp::Cut { through: mid(2) }]);
    assert_eq!(weighed(&session), 20_200);
}

/// Reasoning the runner strips at its signed floor is in no request, so a
/// cut through it gives nothing back.
#[test]
fn reasoning_stripped_at_the_signed_floor_is_not_given_back() {
    use cortexkit_role_compaction::part::Seal;

    let (mut session, _, _) = chat(Vec::new());
    let thinking = |ordinal: u64| {
        let part = Part::new(
            "p",
            PartBody::Reasoning {
                text_bytes: Some(4_000),
                text: None,
            },
        )
        .with_seal(Seal::Signed);
        Entry::new(
            ordinal,
            format!("m{ordinal}"),
            Role::Assistant,
            NOW,
            vec![part],
        )
    };
    session
        .index
        .extend_counted([thinking(1), thinking(2)], Some("family"));
    assert_eq!(session.served_tokens_in(1, 3, u64::MAX), 2_000);
    session.signed_floor = Some("m1".into());
    assert_eq!(session.served_tokens_in(1, 3, u64::MAX), 1_000);

    // The sizes of the whole request leave it out as well.
    let (costs, _) = session.served_costs_with(&[], session.count_served_text());
    let cost = |mid: &str| costs[&(mid.to_owned(), "p".into())];
    assert_eq!((cost("m1"), cost("m2")), (0, 1_000));
}

/// The stretch check asks the plan without starting anything. Were its
/// answer to differ from the pass's own, work could wait for a summary that
/// never starts.
#[test]
fn the_probe_and_the_pass_give_the_same_answer() {
    let mut seen = std::collections::BTreeMap::new();
    for legacy in [false, true] {
        for waiting in 1..=7 {
            for left in [3_000, 22_000, 400_000] {
                let (mut session, _, settings) = chat(with_tail(steps(waiting)));
                session.conditions.last_prompt_tokens = Some(BELOW_THRESHOLD);
                session.use_legacy_summary_scan(legacy);
                let limit = quota(&session, &settings);
                leave_quota(&mut session, &settings, left.min(limit));
                let before = session.drain.clone();
                let held = session.stretch_write_admitted(&settings);
                assert_eq!(session.drain, before, "the probe reserves nothing");
                let (request, log) = crate::test_log::logged(|| session.summary_due(&settings));
                assert_eq!(
                    held,
                    request.is_none(),
                    "{waiting} waiting, {left} tokens of quota, legacy {legacy}"
                );
                assert!(
                    !log.contains("no summary started"),
                    "a chat below the threshold logs nothing: {log}"
                );
                *seen.entry((left, held)).or_insert(0) += 1;
            }
        }
    }
    assert!(!seen.contains_key(&(3_000, false)), "{seen:?}");
    for left in [22_000, 400_000] {
        assert!(seen.contains_key(&(left, true)), "{seen:?}");
        assert!(seen.contains_key(&(left, false)), "{seen:?}");
    }
}

/// With no run on its way the pass at the threshold rebuilds by itself, and
/// the queued drops land in that rebuild; a run that starts still holds them.
/// A quota that only covers a few more messages is no summary on its way
/// either.
#[tokio::test]
async fn queued_drops_land_when_a_run_would_give_back_too_little() {
    for (waiting, left, run) in [
        (3, None, false),
        (6, Some(3_000), false),
        (6, Some(25_000), true),
        (6, None, true),
    ] {
        let entries = with_tail(steps(waiting));
        let (mut session, client, settings) = chat(entries.clone());
        if let Some(left) = left {
            leave_quota(&mut session, &settings, left);
        }
        session.queued.insert(("m2".into(), "p".into()));
        let mut request = notice(&session, 1, entries.last().map(cursor));
        request.token_family = Some("family".into());
        let (summary, log) =
            crate::test_log::logged_async(session.notice(&client, &settings, request)).await;
        assert_eq!(summary.is_some(), run, "{waiting} waiting, quota {left:?}");
        let landed = client
            .offered
            .lock()
            .unwrap()
            .iter()
            .flat_map(|view| &view.edits)
            .any(|edit| {
                matches!(&edit.op, EditOp::Drop { mid, .. } | EditOp::Replace { mid, .. }
                    if mid == "m2")
            });
        assert_eq!(landed, !run, "{waiting} waiting, quota {left:?}: {log}");
        assert_eq!(session.queued.is_empty(), !run);
    }
}

#[test]
fn a_run_near_the_threshold_leaves_a_small_remnant_of_the_quota() {
    let (mut session, _, settings) = chat(with_tail(steps(8)));
    leave_quota(&mut session, &settings, 3_000);
    // A run keeps its first message even when the grant is smaller.
    holds_back(
        &mut session,
        &settings,
        "the part of the range the drain quota still covers gives back 5000 tokens, below 20000",
    );
    // The quota's next window pays for the whole range.
    session.drain.window_started_at -= drain::WINDOW_MS;
    let request = starts(&mut session, &settings);
    assert_eq!((request.from, request.until), (1, 9));

    // A remnant that covers enough is still used.
    let (mut session, _, settings) = chat(with_tail(steps(8)));
    leave_quota(&mut session, &settings, 25_000);
    let request = starts(&mut session, &settings);
    assert_eq!((request.from, request.until), (1, 6));
    assert_eq!(session.reservation.unwrap().tokens, 25_000);
}

/// New messages arrive behind a full per-run cap, so a start that was almost
/// all dropped can never grow to 2% by itself. The runs pass it slice by
/// slice when the history behind it gives back enough.
#[test]
fn a_capped_range_counts_the_history_waiting_behind_its_cap() {
    let (mut session, _, settings) = chat(with_tail(steps(32)));
    show(&mut session, (1..=28).map(drop_part).collect());
    let request = starts(&mut session, &settings);
    assert_eq!(
        (request.from, request.until),
        (1, 28),
        "the per-run cap of 136,500 tokens ends the first run"
    );
    assert_eq!(session.served_tokens_in(1, 28, u64::MAX), 0);

    session.summarizing = false;
    session.reservation = None;
    session.drain = drain::Drain::default();
    summarized(&mut session, 1, 27);
    let request = starts(&mut session, &settings);
    assert_eq!((request.from, request.until), (28, 33));

    // Dropped history with too little behind it still waits.
    let (mut session, _, settings) = chat(with_tail(steps(31)));
    show(&mut session, (1..=28).map(drop_part).collect());
    holds_back(
        &mut session,
        &settings,
        "the range gives back 15000 tokens, below 20000",
    );
}

/// The person's newest prompt holds the whole turn back. Its floor is lifted
/// only for a range that gives back enough, so queued work never waits for a
/// lift that would start nothing.
#[test]
fn the_floor_is_not_marked_for_a_range_that_gives_back_too_little() {
    let long_turn = |waiting: u64| {
        let mut entries = vec![prompt(1)];
        entries.extend((2..=waiting + 1).map(|n| call(n, STEP, 0)));
        chat(with_tail(entries))
    };
    let (mut session, _, settings) = long_turn(3);
    holds_back(
        &mut session,
        &settings,
        "the range gives back 15006 tokens, below 20000",
    );
    assert!(session.floor_pending_for.is_none(), "no mark is set");

    // A mark from an earlier pass whose range has shrunk since is not taken,
    // and holds no work while it waits.
    let mark = Some((1, "m1".to_owned()));
    session.floor_pending_for = mark.clone();
    holds_back(
        &mut session,
        &settings,
        "the range gives back 15006 tokens, below 20000",
    );
    assert_eq!(session.floor_pending_for, mark, "the mark is not taken");
    assert!(session.floor_lifted_for.is_none(), "the lift is not spent");
    let mut marked = session.clone();
    session.floor_pending_for = None;

    grow(&mut session, call(TAIL + 5, STEP, 0));
    let pass = session.decide_notice(&settings);
    assert!(pass.summary.is_none());
    assert_eq!(session.floor_pending_for, Some((1, "m1".into())));
    assert!(!pass.rebuild, "the queued work waits for the lift");
    let request = starts(&mut session, &settings);
    assert_eq!((request.from, request.until), (1, 6));
    assert_eq!(session.floor_lifted_for.as_deref(), Some("m1"));

    // The waiting mark lifts the floor as soon as the range is worth it.
    grow(&mut marked, call(TAIL + 5, STEP, 0));
    let request = starts(&mut marked, &settings);
    assert_eq!((request.from, request.until), (1, 6));
    assert_eq!(marked.floor_lifted_for.as_deref(), Some("m1"));
    assert!(marked.floor_pending_for.is_none());

    // Nor does a mark hold work for a range the quota cuts to a remnant.
    let (mut session, _, settings) = long_turn(6);
    leave_quota(&mut session, &settings, 6_000);
    for mark in [None, mark] {
        session.floor_pending_for = mark.clone();
        holds_back(
            &mut session,
            &settings,
            "the part of the range the drain quota still covers gives back 5006 tokens",
        );
        assert_eq!(session.floor_pending_for, mark);
        assert!(session.floor_lifted_for.is_none());
    }
}

/// Queued work waits for the lift while the marked range is worth a run, also
/// when an earlier pass found the range too small.
#[test]
fn a_mark_found_too_small_before_holds_work_again_once_it_is_worth_a_run() {
    let long_turn = |waiting: u64| {
        let mut entries = vec![prompt(1)];
        entries.extend((2..=waiting + 1).map(|n| call(n, STEP, 0)));
        chat(with_tail(entries))
    };
    let mark = Some((1, "m1".to_owned()));

    // The run that took the mark gave up, and the lift is still to come.
    let (mut session, _, settings) = long_turn(4);
    session.floor_pending_for = mark.clone();
    session.floor_lift_short = true;
    assert!(!session.floor_lift_ready(&settings));
    starts(&mut session, &settings);
    session.summarizing = false;
    session.floor_pending_for = mark.clone();
    assert!(session.floor_lift_ready(&settings));

    // The pass of a late statement takes no mark, but it can set one for a
    // newer prompt than the mark that was found too small.
    let (mut session, _, settings) = long_turn(4);
    session.floor_pending_for = Some((1, "gone".into()));
    session.floor_lift_short = true;
    session.statement_late = true;
    assert!(session.summary_due(&settings).is_none());
    assert_eq!(session.floor_pending_for, mark);
    assert!(session.floor_lift_ready(&settings));
}

/// What a pass read of a long chat serves the next one, so a pass costs what
/// changed and not the chat.
#[test]
fn a_pass_keeps_what_it_read_for_the_next_one() {
    let (mut session, _, settings) = chat(with_tail(steps(3)));
    let empty = format!("{:?}", crate::summary::due::Window::default());
    assert_eq!(format!("{:?}", session.due_window), empty);
    assert!(session.summary_due(&settings).is_none());
    let read = format!("{:?}", session.due_window);
    assert_ne!(read, empty);
    session.stretch_write_admitted(&settings);
    assert_eq!(format!("{:?}", session.due_window), read);
}

/// A published summary gives its room back only when the view is rebuilt, so
/// usage is still at the threshold when the next few messages leave the tail.
#[test]
fn a_summary_not_in_the_view_yet_is_not_followed_by_a_run_for_a_few_messages() {
    let mut entries = steps(20);
    entries.extend((21..=23).map(|n| call(n, 3_000, 0)));
    let (mut session, _, settings) = chat(with_tail(entries));
    summarized(&mut session, 1, 20);
    assert!(session.latest.is_none(), "no view shows the summary");
    holds_back(
        &mut session,
        &settings,
        "the range gives back 9000 tokens, below 20000: messages 21..24",
    );
}

/// Until the summaries reach a moved or imported chat's move floor, the
/// runner takes no view, so the summary must come however little it frees.
#[test]
fn a_chat_short_of_its_move_floor_is_summarized_however_little_it_gives_back() {
    let (mut session, _, settings) = chat(with_tail(steps(3)));
    session.move_floor = Some(MoveFloor {
        ordinal: 3,
        mid: "m3".into(),
    });
    leave_quota(&mut session, &settings, 12_000);
    let request = session
        .decide_notice(&settings)
        .summary
        .expect("the summary the views wait for");
    assert_eq!(request.trigger, Some("proactive"));
    assert_eq!((request.from, request.until), (1, 3));

    let (mut session, _, settings) = chat(with_tail(steps(6)));
    session.move_floor = Some(MoveFloor {
        ordinal: 3,
        mid: "m3".into(),
    });
    summarized(&mut session, 1, 3);
    holds_back(
        &mut session,
        &settings,
        "the range gives back 15000 tokens, below 20000",
    );
}

/// Weighing a range is asked for only by a run that would otherwise start,
/// and costs what the range costs: never the chat's length, and no more
/// messages than it takes to reach 2%.
#[test]
fn weighing_a_range_costs_the_range_and_not_the_chat() {
    let weighed = |session: &mut Session, settings: &Settings| {
        user_commands::SERVED_ENTRIES_WEIGHED.set(0);
        let _ = crate::test_log::logged(|| session.decide_notice(settings));
        user_commands::SERVED_ENTRIES_WEIGHED.get()
    };
    for summarized_steps in [20, 20_000] {
        let mut entries = steps(summarized_steps);
        let next = summarized_steps + 1;
        entries.extend((next..next + 3).map(|n| call(n, 3_000, 0)));
        let (mut session, _, settings) = chat(with_tail(entries));
        // The view still cuts nothing and carries old drops all over.
        show(
            &mut session,
            (1..=summarized_steps).step_by(2).map(drop_part).collect(),
        );
        summarized(&mut session, 1, summarized_steps);
        assert_eq!(weighed(&mut session, &settings), 3);

        session.conditions.last_prompt_tokens = Some(400_000);
        assert_eq!(
            weighed(&mut session, &settings),
            0,
            "far below the threshold"
        );
        session.conditions.last_prompt_tokens = Some(AT_THRESHOLD);
        session.drain.window_started_at = session.clock();
        session.drain.spent = quota(&session, &settings);
        assert_eq!(weighed(&mut session, &settings), 0, "the quota is spent");
        session.drain = drain::Drain::default();
        session.conditions.last_prompt_tokens = Some(900_000);
        assert_eq!(weighed(&mut session, &settings), 0, "in the force band");
    }
    let (mut session, _, settings) = chat(with_tail(steps(24)));
    assert_eq!(weighed(&mut session, &settings), 4, "2% is reached after 4");
    assert!(session.summarizing);
}
