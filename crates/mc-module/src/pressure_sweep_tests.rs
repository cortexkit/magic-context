use super::*;
use serde_json::json;

const HIGH: u64 = 65_000;
const LOW: u64 = 1_000;

fn tool(ordinal: u64, bytes: u64) -> Entry {
    let mid = format!("tool-{ordinal}");
    let mut part = output_part("p", ordinal);
    if let PartBody::Tool(tool) = &mut part.body {
        tool.input = json!({"path": mid}).into();
        tool.output_bytes = Some(bytes);
    }
    Entry::new(ordinal, mid, Role::Assistant, ordinal, vec![part])
}

fn tools(from: u64, to: u64) -> impl Iterator<Item = Entry> {
    (from..=to).map(|n| tool(n, 80))
}

fn tool_key(n: u64) -> lanes::PartKey {
    (format!("tool-{n}"), "p".into())
}

fn covered(session: &Session, n: u64) -> bool {
    session.next_covered.contains(&tool_key(n))
}

fn low(session: &mut Session, settings: &Settings) {
    session.conditions.last_prompt_tokens = Some(LOW);
    session.end_pressure_stay_below(settings, Standing::Current);
}

fn apply(session: &mut Session, view: View) {
    let applied = view.applied();
    session.accept(view);
    session.settle_unconfirmed(Some(&applied), &[]);
}

async fn reading(session: &mut Session, client: &Client, settings: &Settings, tokens: u64) {
    let mut request = notice(session, session.seq + 1, session.index.cursor());
    request.applied_view = session.latest.as_ref().map(View::applied);
    request.conditions.last_prompt_view = Some(session.latest.as_ref().map_or(0, |v| v.version));
    request.conditions.last_prompt_tokens = Some(tokens);
    session.notice(client, settings, request).await;
}

#[test]
fn first_pass_only_marks_small_results_and_next_stay_sweeps_them_together() {
    let (mut session, _, _, _, settings) = fixture();
    session.index.extend(tools(1, 5));
    session.conditions.last_prompt_tokens = Some(HIGH);
    assert_eq!(session.build(&settings, None, false, None), (None, 0));
    assert_eq!(session.reclaim_bookmark, 5);
    assert!(session.swept_this_stay);
    low(&mut session, &settings);
    session.index.extend(tools(6, 9));
    session.conditions.last_prompt_tokens = Some(HIGH);
    let (view, freed) = session.build(&settings, None, false, None);
    let view = view.expect("the next stay sweeps every now-unprotected marked result");
    assert_eq!(
        session.next_covered,
        (1..=5).map(tool_key).collect::<Vec<_>>()
    );
    assert!(freed >= 5 * 20);
    apply(&mut session, view);
    assert_eq!(session.reclaim_bookmark, 9);
}

#[test]
fn a_second_accepted_view_in_the_same_stay_leaves_marked_tools_and_the_mark() {
    let (mut session, _, _, _, settings) = fixture();
    session.index.extend(tools(1, 8));
    session.conditions.last_prompt_tokens = Some(HIGH);
    session.queued.insert(tool_key(1));
    let view = session.build(&settings, None, false, None).0.unwrap();
    assert_eq!(session.next_covered, [tool_key(1)]);
    apply(&mut session, view);
    assert_eq!(session.reclaim_bookmark, 8);

    session.index.extend(tools(9, 10));
    session.queued.insert(tool_key(2));
    let view = session.build(&settings, None, false, None).0.unwrap();
    assert_eq!(session.next_covered, [tool_key(2)]);
    apply(&mut session, view);
    assert_eq!(session.reclaim_bookmark, 8);
}

#[tokio::test]
async fn a_late_refusal_cannot_restore_the_stay_that_a_lower_reading_ended() {
    let (mut session, client, _, _, settings) = fixture();
    session.index.extend(tools(1, 8));
    *client.entries.lock().unwrap() = session.index.entries().to_vec();
    session.conditions.last_prompt_tokens = Some(HIGH);
    assert!(session.build(&settings, None, false, None).0.is_none());
    assert_eq!(session.reclaim_bookmark, 8);

    session.queued.insert(tool_key(1));
    let offered = session.build(&settings, None, false, None).0.unwrap();
    assert_eq!(session.next_covered, [tool_key(1)]);
    let version = offered.version;
    assert!(session.publish(&client, offered).await);
    assert!(session.unconfirmed[0].before.swept_this_stay);

    // The runner still applies no view, and reports a different prompt size
    // without a view version. This reading counts without confirming the offer.
    let mut lower = notice(&session, 1, session.index.cursor());
    lower.conditions.last_prompt_tokens = Some(LOW);
    lower.conditions.last_prompt_view = None;
    session.notice(&client, &settings, lower).await;
    assert!(!session.reading_stale);
    assert!(!session.swept_this_stay);
    assert_eq!(session.unconfirmed[0].view.version, version);

    let mut crossing = notice(&session, 2, session.index.cursor());
    crossing.conditions.last_prompt_tokens = Some(HIGH);
    crossing.conditions.last_prompt_view = Some(0);
    crossing.events.push(Event::ViewRefused {
        version,
        refusal: ViewRefusal::StalePart {
            mid: "tool-1".into(),
            part: "p".into(),
        },
    });
    session.notice(&client, &settings, crossing).await;
    assert!(
        client
            .offered
            .lock()
            .unwrap()
            .iter()
            .any(|view| { view.version > version && view_edits_message(view, "tool-2") }),
        "the late refusal must not prevent the new stay from sweeping a marked result"
    );
}

#[test]
fn below_threshold_a_summary_model_ride_and_flush_leave_tools_and_mark_alone() {
    use super::head_bytes_tests::{add_summary, head};

    let dir = scratch("below-threshold-pressure-sweep");
    let (mut session, settings) = head(&dir);
    let view = session.build(&settings, None, false, None).0.unwrap();
    apply(&mut session, view);
    session.index.extend(tools(61, 69));
    session.reclaim_bookmark = 63;
    session.conditions.last_prompt_tokens = Some(LOW);
    add_summary(&session, 4, "Published a new summary.");
    session.load_summaries();
    session.summary_unshown = true;
    let view = session.build(&settings, None, false, None).0.unwrap();
    assert!(view.edits.iter().any(|edit| head::is_head(&edit.op)));
    assert!(!covered(&session, 61));
    apply(&mut session, view);
    assert_eq!(session.reclaim_bookmark, 63);

    session.queued.insert(tool_key(64));
    let mut ride = RideRequest::new(
        vec![RideCause::ModelChange],
        LOW,
        session.conditions.clone(),
    );
    ride.applied_view = session.latest.as_ref().map(View::applied);
    let view = session
        .ride(&settings, &ride)
        .expect("the queued drop makes a ride view");
    assert!(!view_edits_message(&view, "tool-61"));
    assert_eq!(session.reclaim_bookmark, 63);
    session.settle_unconfirmed(Some(&view.applied()), &[]);

    session.queued.insert(tool_key(65));
    let view = session
        .build_for(&settings, None, false, None, true)
        .0
        .unwrap();
    assert_eq!(session.next_covered, [tool_key(65)]);
    apply(&mut session, view);
    assert_eq!(session.reclaim_bookmark, 63);
    assert!(!session.swept_this_stay);

    session.conditions.last_prompt_tokens = Some(HIGH);
    session.reading_stale = false;
    add_summary(&session, 5, "Published while there was pressure.");
    session.load_summaries();
    session.summary_unshown = true;
    let view = session.build(&settings, None, false, None).0.unwrap();
    assert!(covered(&session, 61));
    apply(&mut session, view);
    assert!(session.swept_this_stay);
    assert_eq!(session.reclaim_bookmark, 69);
    drop(session);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_first_pressure_pass_after_a_fresh_move_view_only_marks_the_tail() {
    use super::head_bytes_tests::head;

    let dir = scratch("fresh-move-pressure-sweep");
    let (mut session, settings) = head(&dir);
    let view = session
        .first_view_after_move(&settings, Some((12, "m12")))
        .unwrap();
    assert!(view
        .edits
        .iter()
        .any(|edit| matches!(&edit.op, EditOp::Cut { through } if through == "m12")));
    session.index.extend([text(12, "m12")]);
    session.index.extend(tools(13, 18));
    session.conditions.last_prompt_tokens = Some(HIGH);
    let (view, freed) = session.build(&settings, None, false, None);
    assert_eq!(freed, 0);
    if let Some(view) = view {
        assert!(session.next_covered.is_empty());
        apply(&mut session, view);
    }
    assert_eq!(session.reclaim_bookmark, 18);
    assert!(session.swept_this_stay);
    drop(session);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_stale_low_reading_never_rearms_the_sweep() {
    let (mut session, client, _, _, settings) = fixture();
    session.index.extend(tools(1, 7));
    *client.entries.lock().unwrap() = session.index.entries().to_vec();
    session.conditions.last_prompt_tokens = Some(HIGH);
    session.queued.insert(tool_key(1));
    let view = session.build(&settings, None, false, None).0.unwrap();
    let applied = view.applied();
    apply(&mut session, view);

    let mut stale = notice(&session, 1, session.index.cursor());
    stale.applied_view = Some(applied);
    stale.conditions.last_prompt_tokens = Some(LOW);
    stale.conditions.last_prompt_view = Some(0);
    session.notice(&client, &settings, stale).await;
    assert!(session.reading_stale);
    assert!(session.swept_this_stay);
    reading(&mut session, &client, &settings, HIGH).await;
    assert!(client.offered.lock().unwrap().is_empty());
    reading(&mut session, &client, &settings, LOW).await;
    assert!(!session.swept_this_stay);
}

#[tokio::test]
async fn a_keep_answer_protects_its_parts_after_restart_until_the_next_answer() {
    let (mut session, client, route, mut setup, settings) = fixture();
    session.index.extend(tools(1, 7));
    session.conditions.last_prompt_tokens = Some(HIGH);
    assert!(session.build(&settings, None, false, None).0.is_none());
    low(&mut session, &settings);
    session.index.extend([keep_call(8, "ctx_keep")]);
    session
        .tool(
            &client,
            &settings,
            "ctx_keep",
            &json!({"tags":"1", "note":"first item"}),
        )
        .await
        .unwrap();
    let chosen = session.ready_keep(true).cloned().unwrap();
    let view = session
        .build(&settings, None, false, Some(&chosen))
        .0
        .unwrap();
    setup.applied_view = Some(view.applied());
    let mut answer = AppliedViewAnswer::new();
    answer.view = Some(view.clone());
    *client.applied.lock().unwrap() = Some(answer);
    apply(&mut session, view);
    assert_eq!(session.kept_parts, [tool_key(1)].into());

    let raw = serde_json::to_string(&session.durable()).unwrap();
    session.index.extend(tools(9, 13));
    *client.entries.lock().unwrap() = session.index.entries().to_vec();
    setup.newest = session.index.cursor();
    let mut restarted = Session::new(&route, &setup, session.features, None);
    restarted.restore(serde_json::from_str(&raw).unwrap());
    restarted
        .setup(&client, &settings, &route, &setup, session.features)
        .await;
    restarted.conditions.last_prompt_tokens = Some(HIGH);
    let view = restarted.build(&settings, None, false, None).0.unwrap();
    assert!(!covered(&restarted, 1));
    assert!(covered(&restarted, 7));
    apply(&mut restarted, view);
    assert_eq!(restarted.kept_parts, [tool_key(1)].into());

    restarted.index.extend([keep_call(14, "ctx_keep")]);
    restarted
        .tool(
            &client,
            &settings,
            "ctx_keep",
            &json!({"tags":"9", "note":"different item"}),
        )
        .await
        .unwrap();
    let chosen = restarted.ready_keep(true).cloned().unwrap();
    let view = restarted
        .build(&settings, None, false, Some(&chosen))
        .0
        .unwrap();
    assert!(covered(&restarted, 1));
    apply(&mut restarted, view);
    assert_eq!(restarted.kept_parts, [tool_key(9)].into());
}

fn keep_requests(client: &Client) -> usize {
    client
        .sent
        .lock()
        .unwrap()
        .iter()
        .filter(|send| {
            send.delivery_order()
                .ok()
                .flatten()
                .and_then(|order| order.dedupe_key)
                .as_deref()
                == Some(crate::nudges::KEEP_KIND)
        })
        .count()
}

#[tokio::test]
async fn ask_after_small_real_savings_but_not_after_a_pass_that_frees_enough() {
    for (queued, expected) in [(false, 1), (true, 0)] {
        let (mut session, client, _, _, settings) = fixture();
        session.index.extend([tool(1, 240_000)]);
        session.index.extend(tools(2, 6));
        *client.entries.lock().unwrap() = session.index.entries().to_vec();
        if queued {
            session.queued.insert(tool_key(1));
        }
        reading(&mut session, &client, &settings, HIGH).await;
        assert_eq!(keep_requests(&client), expected);
        if !queued {
            assert_eq!(session.keep_due, Some(0));
            assert_eq!(session.reclaim_bookmark, 6);
            assert!(client.offered.lock().unwrap().is_empty());
            reading(&mut session, &client, &settings, HIGH).await;
            assert_eq!(keep_requests(&client), 1);
        }
    }
}

#[tokio::test]
async fn a_hundred_percent_asks_once_each_stay_even_after_sixty_percent_savings() {
    let (mut session, client, _, _, mut settings) = fixture();
    settings.keep_min_recovery_percentage = 100.0;
    session.index.extend([tool(1, 240_000)]);
    session.index.extend(tools(2, 7));
    *client.entries.lock().unwrap() = session.index.entries().to_vec();
    reading(&mut session, &client, &settings, HIGH).await;
    assert_eq!(keep_requests(&client), 1);
    session.queued.insert(tool_key(2));
    reading(&mut session, &client, &settings, HIGH).await;
    assert_eq!(client.offered.lock().unwrap().len(), 1);
    assert_eq!(keep_requests(&client), 1);

    reading(&mut session, &client, &settings, LOW).await;
    reading(&mut session, &client, &settings, HIGH).await;
    assert!(session.keep_due.is_some_and(|freed| freed >= 60_000));
    assert_eq!(keep_requests(&client), 2);
}

#[tokio::test]
async fn a_ride_makes_keep_due_only_until_a_current_low_notice() {
    for (tokens, expected) in [(HIGH, 1), (LOW, 0)] {
        let (mut session, client, _, _, settings) = fixture();
        session.index.extend(tools(1, 5));
        *client.entries.lock().unwrap() = session.index.entries().to_vec();
        session.queued.insert(tool_key(1));
        let mut conditions = session.conditions.clone();
        conditions.last_prompt_tokens = Some(HIGH);
        let ride = RideRequest::new(vec![RideCause::ModelChange], HIGH, conditions);
        let view = session.ride(&settings, &ride).unwrap();
        assert!(session.keep_due.is_some());
        let mut answer = AppliedViewAnswer::new();
        answer.view = Some(view);
        *client.applied.lock().unwrap() = Some(answer);
        assert_eq!(keep_requests(&client), 0);
        reading(&mut session, &client, &settings, tokens).await;
        reading(&mut session, &client, &settings, tokens).await;
        assert_eq!(keep_requests(&client), expected);
        assert_eq!(session.keep_due.is_some(), tokens == HIGH);
    }
}

#[tokio::test]
async fn a_keep_request_waits_for_the_runner_to_take_an_unanswered_offer() {
    let (mut session, client, _, _, settings) = fixture();
    session.index.extend(tools(1, 5));
    *client.entries.lock().unwrap() = session.index.entries().to_vec();
    session.queued.insert(tool_key(1));
    *client.lose_apply_answers.lock().unwrap() = 1;

    reading(&mut session, &client, &settings, HIGH).await;
    assert_eq!(client.offered.lock().unwrap().len(), 1);
    assert!(session.reoffer_pending);
    assert!(session.keep_due.is_some());
    assert_eq!(
        keep_requests(&client),
        0,
        "the runner has not taken the offer yet"
    );

    // The next notice reports that the runner did apply the unanswered offer.
    reading(&mut session, &client, &settings, HIGH).await;
    assert!(!session.reoffer_pending);
    assert_eq!(keep_requests(&client), 1);
}

#[tokio::test]
async fn a_due_keep_request_waits_for_current_pressure_after_a_stale_low_reading() {
    let (mut session, client, _, _, settings) = fixture();
    session.index.extend(tools(1, 5));
    *client.entries.lock().unwrap() = session.index.entries().to_vec();
    session.queued.insert(tool_key(1));
    let mut conditions = session.conditions.clone();
    conditions.last_prompt_tokens = Some(HIGH);
    let ride = RideRequest::new(vec![RideCause::ModelChange], HIGH, conditions);
    let view = session.ride(&settings, &ride).unwrap();
    let due = session.keep_due;
    assert!(due.is_some());

    // The report confirms the ride's view, but a smaller measurement from
    // before that view neither ends the stay nor confirms current pressure.
    let mut stale = notice(&session, 1, session.index.cursor());
    stale.applied_view = Some(view.applied());
    stale.conditions.last_prompt_view = Some(0);
    stale.conditions.last_prompt_tokens = Some(LOW);
    session.notice(&client, &settings, stale).await;
    assert!(session.reading_stale);
    assert!(!session.reoffer_pending);
    assert_eq!(session.keep_due, due);
    assert_eq!(
        keep_requests(&client),
        0,
        "a pending question is not evidence of pressure"
    );

    reading(&mut session, &client, &settings, HIGH).await;
    assert_eq!(keep_requests(&client), 1);
}

#[test]
fn a_restart_in_the_same_stay_keeps_the_sweep_spent_and_alpha6_reads_the_mark() {
    let (mut session, _, route, setup, settings) = fixture();
    session.index.extend(tools(1, 7));
    session.conditions.last_prompt_tokens = Some(HIGH);
    assert!(session.build(&settings, None, false, None).0.is_none());
    let raw = serde_json::to_string(&session.durable()).unwrap();
    let alpha6: crate::store::live_reader::Durable = serde_json::from_str(&raw).unwrap();
    assert_eq!(
        (alpha6.reclaim_bookmark, alpha6.notice_reclaim_bookmark),
        (7, 7)
    );
    let mut restarted = Session::new(&route, &setup, session.features, None);
    restarted.restore(serde_json::from_str(&raw).unwrap());
    restarted.index.extend(tools(1, 11));
    restarted.index_ready = true;
    assert_eq!(restarted.build(&settings, None, false, None), (None, 0));
    assert_eq!(restarted.reclaim_bookmark, 7);
    assert!(restarted.swept_this_stay);
    assert_eq!(restarted.keep_due, Some(0));
}
