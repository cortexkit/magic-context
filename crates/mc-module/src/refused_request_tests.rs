//! A chat whose request does not fit, from the refusal to the message that
//! goes through again.
//!
//! The chats here hold 40k of older conversation, measured by the last
//! reading, in a window of 99k usable tokens. A message or tool results of
//! 70k then make a request of 110k, which the provider refuses. No reading
//! ever shows that size.

use super::*;
use cortexkit_role_compaction::tokens::PartTokens;

const USABLE: u64 = 99_000;
const REFUSED: u64 = 110_000;
const READING: u64 = 40_000;

fn said(ordinal: u64, role: Role, tokens: u64) -> Entry {
    let mut entry = text(ordinal, &format!("m{ordinal}"));
    entry.role = role;
    entry.parts[0].tokens = Some(PartTokens::count(tokens));
    entry
}

fn result(ordinal: u64, tokens: u64) -> Entry {
    let mut part = output_part("p", ordinal);
    part.tokens = Some(PartTokens::tool(0, tokens));
    Entry::new(
        ordinal,
        format!("m{ordinal}"),
        Role::Assistant,
        ordinal,
        vec![part],
    )
}

/// Eight messages of 5k, then `newest`.
fn chat(preset: &str, newest: Vec<Entry>) -> (Session, Client, Settings) {
    let (mut session, client, _, _, settings) = fixture();
    session.preset = crate::catalog::Preset::parse(preset).unwrap();
    session.features = crate::preset::features(preset).unwrap();
    session.conditions.last_prompt_tokens = Some(READING);
    let mut entries: Vec<_> = (1..=8)
        .map(|n| {
            let role = if n % 2 == 1 {
                Role::User
            } else {
                Role::Assistant
            };
            said(n, role, 5_000)
        })
        .collect();
    entries.extend(newest);
    *client.entries.lock().unwrap() = entries.clone();
    session.index.extend_counted(entries, Some("family"));
    session.index_ready = true;
    (session, client, settings)
}

/// Give a head chat the view it starts with, so the sizes below hold its
/// head too. The head has nothing to show, so the build leaves it out.
fn with_head(session: &mut Session, settings: &Settings) {
    session.fold_due = true;
    assert!(session.build(settings, None, true, None).0.is_none());
    let view = shown_head(session, settings);
    session.accept(view.clone());
    session.settle_unconfirmed(Some(&view.applied()), &[]);
}

fn long_message() -> Vec<Entry> {
    vec![said(9, Role::User, 70_000)]
}

fn over_limit(session: &Session, stated: Option<u64>) -> RideRequest {
    let mut ride = RideRequest::new(
        vec![RideCause::OverLimit],
        1_000,
        session.conditions.clone(),
    );
    ride.request_tokens = stated;
    ride.applied_view = session.latest.as_ref().map(View::applied);
    ride
}

/// The ride's view and whether the refusal starts a summary.
fn refuse(
    session: &mut Session,
    settings: &Settings,
    stated: Option<u64>,
) -> (Option<View>, Option<run::Request>) {
    let ride = over_limit(session, stated);
    let view = session.ride(settings, &ride);
    (view, session.refusal_summary(settings))
}

fn summary_of(session: &Session, from: u64, until: u64) -> run::Summarized {
    let compartment = serde_json::from_value(serde_json::json!({
        "sequence": session.summaries.len(), "start_message": from, "end_message": until - 1,
        "start_message_id": format!("m{from}"), "end_message_id": format!("m{}", until - 1),
        "title": "Earlier work", "content": "The earlier work.", "p1": "Earlier work."
    }))
    .unwrap();
    run::Summarized {
        telemetry: None,
        validated: crate::summary::validate::ValidatedChunk {
            compartments: vec![compartment],
            ..Default::default()
        },
        source: run::PublicationSource::new(from, until, session.index.entries()),
        publication: None,
        continuation: None,
    }
}

async fn finish(
    session: &mut Session,
    client: &Client,
    settings: &Settings,
    run: &run::Request,
) -> Option<View> {
    let summary = summary_of(session, run.from, run.until);
    let before = client.offered.lock().unwrap().len();
    session
        .summary_finished(client, settings, Ok(Some(summary)), 100)
        .await;
    let offered = client.offered.lock().unwrap();
    offered.get(before).cloned()
}

fn cuts(view: &View) -> bool {
    view.edits
        .iter()
        .any(|edit| matches!(edit.op, EditOp::Cut { .. }))
}

fn drops(view: Option<&View>) -> usize {
    view.into_iter()
        .flat_map(|view| &view.edits)
        .filter(|edit| matches!(edit.op, EditOp::Drop { .. } | EditOp::Replace { .. }))
        .count()
}

#[test]
fn refused_request_that_no_drop_makes_fit_starts_a_summary() {
    // Stated by the provider, estimated from the window, and counted by the
    // module itself: the message alone can't make the last one larger than
    // the window, so there the older messages are larger.
    let mut own = long_message();
    own.push(said(10, Role::User, 5_000));
    for (newest, stated) in [
        (long_message(), Some(REFUSED)),
        (vec![said(9, Role::User, 20_000)], None),
        (own, None),
    ] {
        let (mut session, _, settings) = chat("head", newest);
        let (view, run) = refuse(&mut session, &settings, stated);
        assert_eq!(drops(view.as_ref()), 0, "{stated:?}");
        let run = run.expect("a hopeless refusal starts a summary");
        assert_eq!(run.from, 1);
        assert!(run.emergency);
        assert_eq!(run.trigger, Some("force"));
        // The refusal is no reading: nothing else sees more than 40%.
        assert_eq!(session.pressure().last_prompt_tokens, Some(READING));
        assert!(!pass::in_force_band(&session.pressure(), &settings));
        assert!(!session.emergency_latched);
        assert!(
            session.refusal_summary(&settings).is_none(),
            "asked only once per refusal"
        );
    }
}

/// The summarizer may read only so much in ten minutes. Once that is spent,
/// a chat over the threshold waits. A refused request can't wait: nothing but
/// a summary makes it fit, and the last reading still says 40%.
#[test]
fn refused_request_starts_a_summary_although_the_budget_is_spent() {
    let spent = |reading: u64, spend: bool| {
        let (mut session, _, settings) = chat("head", long_message());
        session.conditions.last_prompt_tokens = Some(reading);
        if spend {
            let usage = crate::summary::drain::Usage {
                now: session.clock(),
                percentage: 70.0,
                threshold: settings.execute_threshold_percentage,
                force: false,
                usable: 10_000_000,
                per_run_cap: 1_000_000,
            };
            session.drain.reserve(&usage, 1_000_000).unwrap();
        }
        (session, settings)
    };
    let over_threshold = 75_000;
    let (mut session, settings) = spent(over_threshold, false);
    assert!(session.summary_due(&settings).is_some());
    let (mut session, settings) = spent(over_threshold, true);
    assert!(session.summary_due(&settings).is_none(), "the budget holds");

    let (mut session, settings) = spent(READING, true);
    let run = refuse(&mut session, &settings, Some(REFUSED)).1;
    assert!(
        run.expect("the refusal gets one run past the budget")
            .emergency
    );
}

#[test]
fn refused_request_at_exactly_the_usable_window_does_not_fit() {
    for (stated, starts) in [(USABLE, true), (USABLE - 1, false)] {
        let (mut session, _, settings) = chat("head", long_message());
        with_head(&mut session, &settings);
        let (_, run) = refuse(&mut session, &settings, Some(stated));
        assert_eq!(run.is_some(), starts, "{stated}");
    }
}

#[test]
fn refused_request_whose_view_makes_it_fit_starts_no_summary() {
    let results = || (9..=12).map(|n| result(n, 15_000)).collect::<Vec<_>>();
    let (mut session, _, settings) = chat("head", results());
    let (view, run) = refuse(&mut session, &settings, Some(REFUSED));
    assert!(drops(view.as_ref()) > 0);
    assert!(run.is_none(), "the drop already made room");
    assert!(!session.refused_request_over());

    // Protected results stay in the request, so the same chat needs a
    // summary when all of them are protected.
    let (mut session, _, mut settings) = chat("head", results());
    settings.protected_tools = [("read".to_owned(), 20)].into();
    let (view, run) = refuse(&mut session, &settings, Some(REFUSED));
    assert_eq!(drops(view.as_ref()), 0);
    assert!(run.is_some());
}

#[test]
fn refused_request_drops_the_same_in_every_preset_and_only_a_head_summarizes() {
    // 20k of results can go from a request of 140k, which still leaves it
    // over the window. The results go in every preset all the same.
    let newest = || {
        let mut entries: Vec<_> = (9..=12).map(|n| result(n, 5_000)).collect();
        entries.push(said(13, Role::User, 80_000));
        entries
    };
    for (preset, starts) in [
        ("head", true),
        ("session", false),
        ("worker", false),
        ("reader", false),
    ] {
        let (mut session, _, settings) = chat(preset, newest());
        let logs = crate::test_log::capture();
        let (view, run) = refuse(&mut session, &settings, Some(140_000));
        assert_eq!(drops(view.as_ref()), 4, "{preset}");
        assert_eq!(run.is_some(), starts, "{preset}");
        // A preset without summaries doesn't claim to look for one.
        assert_eq!(
            logs.text().contains("checking whether a summary can start"),
            starts,
            "{preset}"
        );
    }
}

#[test]
fn refused_request_starts_no_second_summary_and_says_why_when_none_can_start() {
    let (mut session, _, settings) = chat("head", long_message());
    session.summarizing = true;
    assert!(refuse(&mut session, &settings, Some(REFUSED)).1.is_none());

    // Everything is summarized but the message the request ends on.
    let (mut session, _, settings) = chat("head", Vec::new());
    session.index = Index::default();
    session
        .index
        .extend_counted([said(1, Role::User, 100_000)], Some("family"));
    let logs = crate::test_log::capture();
    assert!(refuse(&mut session, &settings, Some(REFUSED)).1.is_none());
    assert_eq!(
        logs.text()
            .matches("ck-mc: session: no summary started")
            .count(),
        1,
        "{}",
        logs.text()
    );
}

#[test]
fn refused_request_on_a_late_ride_counts_only_under_the_newest_view() {
    for (named, starts) in [(true, true), (false, false)] {
        let (mut session, _, settings) = chat("head", long_message());
        let view = session.seal_unchecked(Vec::new());
        session.accept(view.clone());
        session.statement_epoch = Some("epoch".into());
        session.statement_seq = Some(5);
        let mut ride = over_limit(&session, Some(REFUSED));
        ride.conditions.statement_epoch = Some("epoch".into());
        ride.conditions.statement_seq = Some(4);
        ride.applied_view = named.then(|| view.applied());
        session.ride(&settings, &ride);
        assert_eq!(session.open_refusal.is_some(), starts);
        assert_eq!(session.refusal_summary(&settings).is_some(), starts);
    }
}

#[tokio::test]
async fn refused_request_shows_the_finished_summary_below_the_threshold() {
    let (mut session, client, settings) = chat("head", long_message());
    let run = refuse(&mut session, &settings, Some(REFUSED)).1.unwrap();
    let view = finish(&mut session, &client, &settings, &run)
        .await
        .expect("the summary's view is handed over at once");
    assert!(cuts(&view));
    assert!(!session.refused_request_over(), "the request fits now");
}

#[tokio::test]
async fn refused_request_followed_by_a_reading_lets_the_summary_wait_as_usual() {
    let (mut session, client, settings) = chat("head", long_message());
    let run = refuse(&mut session, &settings, Some(REFUSED)).1.unwrap();
    // A later request went through and was measured.
    session.conditions.last_prompt_tokens = Some(41_000);
    let view = finish(&mut session, &client, &settings, &run).await;
    assert!(view.is_none(), "{view:?}");
    assert!(session.open_refusal.is_none());
    assert!(session.summary_unshown);
}

/// A notice without a reading, as after a request whose size the provider
/// did not report, says nothing about whether a request went through.
#[tokio::test]
async fn refused_request_stays_open_on_a_notice_without_a_reading() {
    let (mut session, client, settings) = chat("head", long_message());
    let run = refuse(&mut session, &settings, Some(REFUSED)).1.unwrap();
    let newest = client.entries.lock().unwrap().last().map(cursor);
    let mut request = notice(&session, 1, newest);
    request.conditions.last_prompt_tokens = None;
    session.notice(&client, &settings, request).await;
    assert_eq!(session.pressure().last_prompt_tokens, None);
    let view = finish(&mut session, &client, &settings, &run).await;
    assert!(cuts(
        &view.expect("the refused chat still waits for its summary")
    ));
}

/// The worker asks after every ride it takes from its queue, also after one
/// whose deadline passed while it waited there, which is never judged. By
/// then the refusal's summary can have ended.
#[tokio::test]
async fn refused_request_asks_for_one_summary_per_ride() {
    let (mut session, client, settings) = chat("head", long_message());
    let run = refuse(&mut session, &settings, Some(REFUSED)).1.unwrap();
    finish(&mut session, &client, &settings, &run)
        .await
        .unwrap();
    assert!(
        session.refusal_summary(&settings).is_none(),
        "a second summary started without a new ride"
    );
    // A new refusal could start one, so nothing else held it back.
    let (_, run) = refuse(&mut session, &settings, Some(REFUSED + 1));
    assert!(run.is_some());
}

#[tokio::test]
async fn refused_request_is_forgotten_on_a_revert_and_on_setup() {
    let (mut session, client, settings) = chat("head", long_message());
    refuse(&mut session, &settings, Some(REFUSED));
    session.summarizing = false;
    client.entries.lock().unwrap().pop();
    let newest = client.entries.lock().unwrap().last().map(cursor);
    let mut request = notice(&session, 1, newest);
    request.events = vec![Event::TranscriptChanged { from_ordinal: 9 }];
    session.notice(&client, &settings, request).await;
    assert!(session.open_refusal.is_none());

    let (mut session, client, settings) = chat("head", long_message());
    refuse(&mut session, &settings, Some(REFUSED));
    let (_, _, route, mut setup, _) = fixture();
    setup.newest = client.entries.lock().unwrap().last().map(cursor);
    let features = session.features;
    session
        .setup(&client, &settings, &route, &setup, features)
        .await;
    assert!(session.open_refusal.is_none());
}

/// A runner whose ride got no view rides again before its next run's first
/// request, with the count the provider stated for the earlier one.
#[test]
fn refused_request_repeated_with_its_count_adds_the_new_message() {
    let (mut session, _, settings) = chat("head", long_message());
    with_head(&mut session, &settings);
    refuse(&mut session, &settings, Some(REFUSED));
    session.summarizing = false;
    session
        .index
        .extend_counted([said(10, Role::User, 3_000)], Some("family"));
    refuse(&mut session, &settings, Some(REFUSED));
    assert_eq!(session.open_refusal.as_ref().unwrap().size(), 113_000);
    // The correction starts from the last one, not from the first ride.
    refuse(&mut session, &settings, Some(REFUSED));
    assert_eq!(session.open_refusal.as_ref().unwrap().size(), 113_000);
}

#[tokio::test]
async fn refused_request_repeated_after_the_summary_fits_once() {
    let mut newest: Vec<_> = (9..=11).map(|n| result(n, 5_000)).collect();
    newest.push(said(12, Role::User, 65_000));
    let (mut session, client, mut settings) = chat("head", newest);
    settings.protected_tools = [("read".to_owned(), 20)].into();
    let run = refuse(&mut session, &settings, Some(120_000)).1.unwrap();
    finish(&mut session, &client, &settings, &run)
        .await
        .unwrap();
    settings.protected_tools.clear();

    let (view, run) = refuse(&mut session, &settings, Some(120_000));
    assert!(view.is_none(), "results dropped from a request that fits");
    assert!(run.is_none());
    // The same count again is a new refusal: the module's count was wrong.
    let (view, _) = refuse(&mut session, &settings, Some(120_000));
    assert!(drops(view.as_ref()) > 0);
}

/// Another count is another refusal, whatever the module's own count says.
#[tokio::test]
async fn refused_request_with_another_count_is_a_new_refusal() {
    let (mut session, client, settings) = chat("head", long_message());
    let run = refuse(&mut session, &settings, Some(REFUSED)).1.unwrap();
    finish(&mut session, &client, &settings, &run)
        .await
        .unwrap();
    let (_, run) = refuse(&mut session, &settings, Some(REFUSED + 1));
    assert!(run.is_some());
    assert_eq!(session.open_refusal.as_ref().unwrap().size(), REFUSED + 1);
}

#[tokio::test]
async fn refused_request_without_a_count_never_counts_as_fitting() {
    let (mut session, client, settings) = chat("head", long_message());
    let run = refuse(&mut session, &settings, None).1.unwrap();
    finish(&mut session, &client, &settings, &run)
        .await
        .unwrap();
    let (_, run) = refuse(&mut session, &settings, None);
    assert!(run.is_some(), "a repeat looks like a new refusal");
}

#[tokio::test]
async fn refused_request_count_is_forgotten_when_the_model_changes() {
    let (mut session, client, settings) = chat("head", long_message());
    let run = refuse(&mut session, &settings, Some(REFUSED)).1.unwrap();
    finish(&mut session, &client, &settings, &run)
        .await
        .unwrap();
    session.conditions.model = ModelRef::new("test", "other");
    let (_, run) = refuse(&mut session, &settings, Some(REFUSED));
    assert!(run.is_some(), "another model's count says nothing here");
}

#[test]
fn refused_request_count_is_forgotten_when_the_token_family_changes() {
    let (mut session, _, settings) = chat("head", long_message());
    refuse(&mut session, &settings, Some(REFUSED));
    session.summarizing = false;
    session
        .index
        .extend_counted([said(10, Role::User, 3_000)], Some("other"));
    refuse(&mut session, &settings, Some(REFUSED));
    assert_eq!(session.open_refusal.as_ref().unwrap().size(), REFUSED);
}

#[tokio::test]
async fn refused_request_during_a_summary_shows_that_summary_when_it_ends() {
    let (mut session, client, settings) = chat("head", long_message());
    let running = session.begin_summary(&settings, 1, 7, false, false);
    assert!(refuse(&mut session, &settings, Some(REFUSED)).1.is_none());
    let view = finish(&mut session, &client, &settings, &running).await;
    assert!(cuts(
        &view.expect("the refused chat waits for this summary")
    ));
}

/// A refusal that a drop answered is still open, but nothing waits for a
/// summary then: one that ends keeps to the ordinary threshold.
#[tokio::test]
async fn refused_request_that_fits_after_its_view_leaves_a_summary_waiting() {
    let results = (9..=12).map(|n| result(n, 15_000)).collect();
    let (mut session, client, settings) = chat("head", results);
    let running = session.begin_summary(&settings, 1, 7, false, false);
    refuse(&mut session, &settings, Some(REFUSED));
    assert!(session.open_refusal.is_some());
    let view = finish(&mut session, &client, &settings, &running).await;
    assert!(view.is_none(), "{view:?}");
}

/// Only an over-limit ride asks: a later ride about the cache says nothing
/// about the size, even while the refusal is open.
#[test]
fn refused_request_is_judged_only_on_an_over_limit_ride() {
    let (mut session, _, settings) = chat("head", long_message());
    session.summarizing = true;
    refuse(&mut session, &settings, Some(REFUSED));
    session.summarizing = false;
    let mut ride = over_limit(&session, None);
    ride.causes = vec![RideCause::CacheExpired];
    session.ride(&settings, &ride);
    assert!(session.open_refusal.is_some());
    assert!(session.refusal_summary(&settings).is_none());
}

/// After a restart ck-mc may not know the view the runner applies, so it
/// can't tell what the refused request held.
#[test]
fn refused_request_under_an_unknown_view_is_not_judged() {
    let (mut session, _, settings) = chat("head", long_message());
    session.latest_unknown = true;
    let (view, run) = refuse(&mut session, &settings, Some(REFUSED));
    assert!(view.is_none() && run.is_none());
    assert!(session.open_refusal.is_none());
}

/// Reasoning an earlier view failed on stays in the request, although the
/// summary decision counts it as about to go, which would bring 95% down to
/// 43%. The ride has shown what can go, so the refused chat gets its summary.
#[test]
fn refused_request_does_not_wait_for_drops_that_cannot_land() {
    let (mut session, _, mut settings) = chat("head", Vec::new());
    settings.keep_reasoning_tokens = 1;
    let mut entries: Vec<_> = (9..=12)
        .map(|n| {
            let mut entry = said(n, Role::Assistant, 0);
            let mut thought: Part = serde_json::from_value(serde_json::json!({
                "id":"p", "kind":"reasoning", "text":"thinking", "text_bytes":120_000, "digest":""
            }))
            .unwrap();
            thought.tag = None;
            entry.parts = vec![thought];
            entry
        })
        .collect();
    entries.push(said(13, Role::User, 5_000));
    entries.push(said(14, Role::Assistant, 10));
    session.index.extend_counted(entries, Some("family"));
    session
        .failed_parts
        .extend((9..=12).map(|n| (format!("m{n}"), "p".to_owned())));
    assert!(session
        .usage_after_drops(&settings, 95.0)
        .is_some_and(|usage| usage < 48.0));
    assert!(refuse(&mut session, &settings, Some(REFUSED)).1.is_some());
}

#[tokio::test]
async fn refused_request_is_forgotten_when_the_transcript_it_was_counted_on_goes() {
    let refused = || {
        let (mut session, client, settings) = chat("head", long_message());
        refuse(&mut session, &settings, Some(REFUSED));
        session.summarizing = false;
        assert!(session.open_refusal.is_some());
        (session, client, settings)
    };
    // The runner serves another message at a held place, with no event.
    let (mut session, client, settings) = refused();
    let changed = said(9, Role::User, 70_000);
    let mut changed = Entry::new(9, "other", Role::User, 9, changed.parts);
    changed.parts[0].id = "q".into();
    client.entries.lock().unwrap()[8] = changed.clone();
    let mut request = notice(&session, 1, Some(cursor(&changed)));
    request.entries = vec![changed];
    session.notice(&client, &settings, request).await;
    assert!(session.open_refusal.is_none());

    // An event ck-mc doesn't know: what it changed is unknown too.
    let (mut session, client, settings) = refused();
    let newest = client.entries.lock().unwrap().last().map(cursor);
    let mut request = notice(&session, 1, newest);
    request.events =
        vec![serde_json::from_value(serde_json::json!({"event":"later_event"})).unwrap()];
    session.notice(&client, &settings, request).await;
    assert!(session.open_refusal.is_none());

    let (mut session, _, _) = refused();
    session.invalidate_transcript_from(9);
    assert!(session.open_refusal.is_none());
}

/// The correction counts what the runner renders with, up to exactly the
/// usable window.
#[test]
fn refused_request_repeated_is_corrected_by_the_applied_view() {
    for (stated, applied, fits) in [
        (USABLE + 11_000, true, false),
        (USABLE + 10_999, true, true),
        (USABLE + 10_999, false, false),
    ] {
        let mut newest = vec![result(9, 11_000)];
        newest.extend(long_message().into_iter().map(|entry| {
            let mut entry = Entry::new(10, "m10", Role::User, 10, entry.parts);
            entry.parts[0].tag = Some(10);
            entry
        }));
        let (mut session, _, mut settings) = chat("head", newest);
        settings.protected_tools = [("read".to_owned(), 20)].into();
        with_head(&mut session, &settings);
        refuse(&mut session, &settings, Some(stated));
        session.summarizing = false;
        let first = session.latest.as_ref().map(View::applied);
        let view = session.seal_unchecked(vec![EditOp::Drop {
            mid: "m9".into(),
            part: Some("p".into()),
        }]);
        session.accept(view.clone());
        // Accepted, but waiting for the runner's next step in the last case.
        let mut ride = over_limit(&session, Some(stated));
        ride.applied_view = if applied { Some(view.applied()) } else { first };
        session.ride(&settings, &ride);
        assert_eq!(
            session.open_refusal.as_ref().unwrap().fit_assumed(),
            fits,
            "{stated} applied={applied}"
        );
    }
}
