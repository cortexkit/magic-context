use super::*;
use crate::summary::account_wait::{self, AccountWait, SendKind};
use cortexkit_role_compaction::{
    part::Part,
    read::{Entry, Role},
    rules::{EditCost, ProviderRules, SignedParts},
    setup::ModelRef,
};

fn fixture(tokens: u64, long_history: bool) -> Session {
    let route = Route {
        session: SessionRef::new("runner", "harness", "planning"),
        project: None,
        workdir: None,
        paying_agent: None,
        chat_scope: None,
        agent_id: None,
    };
    let request = SetupRequest::new(
        "head",
        ModelRef::new("test", "model"),
        100_000,
        0,
        ProviderRules::new(SignedParts::None, EditCost::Suffix),
        Vec::new(),
        0,
    );
    let mut session = Session::new(
        &route,
        &request,
        crate::preset::features("head").unwrap(),
        None,
    );
    session.conditions.last_prompt_tokens = Some(tokens);
    let text =
        "An account of earlier changes and other work. ".repeat(if long_history { 150 } else { 1 });
    session.index.extend_counted(
        (1..=60).map(|ordinal| {
            Entry::new(
                ordinal,
                format!("m{ordinal}"),
                if ordinal == 60 {
                    Role::User
                } else {
                    Role::Assistant
                },
                ordinal,
                vec![Part::new(
                    "p",
                    PartBody::Text {
                        text: text.clone().into(),
                    },
                )],
            )
        }),
        Some("test/model"),
    );
    session.floor_pending_for = Some((60, "m60".into()));
    session
}

fn account_wait() -> AccountWait {
    let now = account_wait::now_ms();
    AccountWait {
        code: "concurrency_full".into(),
        at_ms: now,
        until_ms: now + 60_000,
        refusal: None,
        cause: crate::summary::account_wait::Cause::AccountLimit,
        person_ending: None,
        no_model: None,
        spend_limit: None,
        send: SendKind::TurnOne,
    }
}

fn pending() -> Box<PendingPublication> {
    Box::new(PendingPublication {
        result: run::Summarized {
            validated: Default::default(),
            telemetry: None,
            source: Default::default(),
            publication: None,
            continuation: None,
        },
        recall: Default::default(),
        error: String::new(),
        previous_through: None,
    })
}

fn snapshot(session: &Session) -> serde_json::Value {
    serde_json::json!({
        "drain": session.drain,
        "running": session.summarizing,
        "publication": session.has_pending_publication(),
        "floor_pending": session.floor_pending_for,
        "floor_lifted": session.floor_lifted_for,
        "account": format!("{:?}", session.account_wait),
        "last_served": session.last_served_ms,
        "reservation": format!("{:?}", session.reservation),
        "run_start": session.run_start.is_some(),
        "no_progress": session.no_progress,
    })
}

#[test]
fn personal_stretch_permission_requires_new_compartments() {
    let dir = tempfile::tempdir().unwrap();
    let route = crate::personal::tests::route(
        dir.path(),
        "published",
        true,
        subc_protocol::scope::ScopeKind::Head,
    );
    let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
    let mut session = Session::new(
        &route,
        &crate::personal::tests::setup("head"),
        crate::preset::features("head").unwrap(),
        Some(db.clone()),
    );
    session.remember_chat_scope(&route);
    assert!(session.personal());
    assert!(session.supports_stretch_writes());

    session.note_stretch_publication(false);
    assert!(!session.take_stretch_check());
    session.note_stretch_publication(true);
    assert!(session.take_stretch_check());

    // After a way back to the old plugin nobody writes for this app's chats.
    let background = Arc::new(crate::personal::Background::default());
    session.personal_background = Some(background.clone());
    assert!(session.supports_stretch_writes());
    background.test_pause(&db, "opencode2");
    assert!(!session.supports_stretch_writes());
}

#[test]
fn an_own_app_hold_blocks_emergency_summaries_until_setup_releases_it() {
    let mut session = fixture(96_000, true);
    let now = account_wait::now_ms();
    let wait = AccountWait::own_app_wait(
        "pi",
        "cost_unknown",
        "No model was configured.",
        None,
        SendKind::TurnOne,
        now,
    )
    .unwrap();
    session.account_refused(wait);
    let last = session.index.entries().last().unwrap().clone();
    session.index.extend_counted(
        [Entry::new(
            last.ordinal + 1,
            "new-user-message",
            Role::User,
            last.ordinal + 1,
            last.parts.clone(),
        )],
        Some("test/model"),
    );
    assert!(session.account_wait_admits_at(96.0, now + 60_000).is_none());

    // Setup from the matching app clears only that app's lasting hold.
    let waiting = session.account_wait.as_ref().unwrap();
    assert_eq!(waiting.refusal.own_app_setup(), Some("pi"));
    session.account_wait = None;
    assert!(session.account_wait_admits_at(96.0, now + 60_000).is_some());
}

/// A model that never writes a usable summary is asked less and less often,
/// and it is asked again by itself.
#[tokio::test]
async fn each_round_without_a_usable_summary_waits_longer_until_one_works() {
    let dir = tempfile::tempdir().unwrap();
    let route = crate::personal::tests::route(
        dir.path(),
        "rounds",
        true,
        subc_protocol::scope::ScopeKind::Head,
    );
    let mut session = Session::new(
        &route,
        &crate::personal::tests::setup("head"),
        crate::preset::features("head").unwrap(),
        None,
    );
    session.remember_chat_scope(&route);
    let client = crate::personal::tests::Runner::default();
    let settings = Settings::default();
    let failed_round = async |session: &mut Session| {
        let now = account_wait::now_ms();
        let wait = AccountWait::own_app_wait(
            "opencode2",
            "tried_out",
            "No sign-in is left to try.",
            None,
            SendKind::TurnOne,
            now,
        )
        .unwrap();
        let error = "invalid turn-one reply".into();
        let result = Err(run::SummaryError::PaidThenWait { error, wait });
        session
            .summary_finished(&client, &settings, result, now)
            .await;
        let refusal = &session.account_wait.as_ref().unwrap().refusal;
        (refusal.until_ms - refusal.at_ms) / account_wait::MIN_WAIT_MS
    };
    for minutes in [15, 30, 60, 120, 240, 360, 360] {
        assert_eq!(failed_round(&mut session).await, minutes);
    }
    let until = session.account_wait.as_ref().unwrap().refusal.until_ms;
    assert!(session.account_wait_admits_at(70.0, until - 1).is_none());
    assert!(session.account_wait_admits_at(70.0, until).is_some());

    // The person changed something in the app.
    assert!(session.release_own_app_wait(true));
    assert!(session.account_wait.is_none());
    assert_eq!(failed_round(&mut session).await, 15);
    assert_eq!(failed_round(&mut session).await, 30);
    // A model served a summary.
    session
        .summary_finished(&client, &settings, Ok(Some(pending().result)), 0)
        .await;
    assert_eq!(failed_round(&mut session).await, 15);
}

/// The app's window shows this row. An open wrap-up must not hide that no
/// model is at work, or a person waits for a summary that nobody writes.
#[tokio::test]
async fn a_round_without_a_usable_summary_says_so_also_in_a_wrapup() {
    let client = crate::personal::tests::Runner::default();
    let settings = Settings::default();
    for paid in [false, true] {
        for wrapup in [false, true] {
            let mut session = fixture(1_000, false);
            session.summarizing = true;
            session.wrapup_attempt = wrapup;
            if wrapup {
                session.wrapup_target = Some(crate::session::wrapup::Target {
                    until: 26,
                    last_mid: "m25".into(),
                    switch: false,
                    host: false,
                });
            }
            let now = account_wait::now_ms();
            let message = "No sign-in is left to try.";
            let wait = AccountWait::own_app_wait(
                "opencode2",
                "tried_out",
                message,
                None,
                SendKind::TurnOne,
                now,
            )
            .unwrap();
            let error = if paid {
                run::SummaryError::PaidThenWait {
                    error: "invalid turn-one reply".into(),
                    wait,
                }
            } else {
                run::SummaryError::NeverRan(wait)
            };
            session
                .summary_finished(&client, &settings, Err(error), now)
                .await;
            let row = session.summarizer_projection().row(now)["summarizer"].clone();
            assert_eq!(row["state"], "waiting", "{paid} {wrapup}: {row}");
            assert_eq!(row["cause"]["code"], "tried_out", "{paid} {wrapup}: {row}");
        }
    }
}

#[test]
fn stretch_probe_agrees_with_ordinary_automatic_admission_and_leaves_state_unchanged() {
    let settings = Settings::default();
    let threshold = (settings.execute_threshold_percentage * 1_000.0) as u64;
    for (case, tokens, long, ordinarily_starts, stretch_admitted) in [
        ("low and short", 1_000, false, false, true),
        (
            "below threshold but ordinary due",
            threshold - 1_000,
            true,
            true,
            false,
        ),
        ("at threshold", threshold, true, true, false),
        ("already running", 1_000, false, false, false),
        ("waiting to publish", 1_000, false, false, false),
        ("account gate closed", threshold - 1_000, true, false, false),
        ("drain spent", threshold - 1_000, true, false, true),
    ] {
        let mut session = fixture(tokens, long);
        match case {
            "already running" => session.summarizing = true,
            "waiting to publish" => session.pending_publication = Some(pending()),
            "account gate closed" => session.account_refused(account_wait()),
            "drain spent" => {
                session.drain.spent = 500_000;
                session.drain.window_started_at = 1;
                session.drain.latch_since = 1;
                session.drain.failure_at = 1;
            }
            _ => {}
        }
        let before = snapshot(&session);
        assert_eq!(
            session.automatic_summary_startable(&settings),
            ordinarily_starts,
            "{case}"
        );
        assert_eq!(
            session.stretch_write_admitted(&settings),
            stretch_admitted,
            "{case}"
        );
        assert_eq!(snapshot(&session), before, "{case}");
        assert_eq!(
            session.summary_due(&settings).is_some(),
            ordinarily_starts,
            "{case}"
        );
    }
}

#[test]
fn ordinary_account_gate_holds_a_stretch_without_being_changed_by_it() {
    let settings = Settings::default();
    let mut session = fixture(1_000, false);
    let wait = account_wait();
    session.account_refused(wait);
    let before = session.account_wait.clone();
    assert!(!session.stretch_write_admitted(&settings));
    assert_eq!(session.account_wait, before);
    session.account_wait.as_mut().unwrap().refusal.until_ms = 0;
    let admitted = session
        .account_wait_admits(1.0)
        .expect("ordinary account wait expired");
    session.note_account_run(admitted, 1.0);
    assert!(session.account_wait.is_none());
    assert!(session.stretch_write_admitted(&settings));
    assert!(session.account_wait.is_none());
}

fn session_with_a_due_stretch() -> (tempfile::TempDir, Session, Settings) {
    use crate::summary::validate::ValidatedCompartment;

    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
    let mut session = fixture(1_000, false);
    session.db = Some(db.clone());
    let body = "Detailed records of changes and reviews. ".repeat(8_000);
    let seeds = [
        // A title longer than the history budget: the history shows no part
        // of this summary, dated or not, so its stretch is due.
        (1, "The first set of changes ".repeat(1_000), body),
        (2, "Recent summary".into(), "Recent assignment.".into()),
    ]
    .map(|(sequence, title, text)| ValidatedCompartment {
        sequence,
        start_message: 10 * sequence - 9,
        end_message: 10 * sequence,
        start_message_id: format!("m{}", 10 * sequence - 9),
        end_message_id: format!("m{}", 10 * sequence),
        title,
        content: text.clone(),
        importance: Some(10),
        p1: Some(text.clone()),
        p2: Some(text),
        p3: None,
        p4: None,
        episode_type: None,
    });
    let owner = session.key.clone();
    db.append_compartments(&owner.harness, &owner.session, &seeds, 1)
        .unwrap();
    crate::summary::stretch::cut_history_stretches(&db, &owner.harness, &owner.session, 1).unwrap();
    session.load_summaries();
    let settings = Settings {
        // About 3,250 tokens of history: a tenth of it is well over twice
        // what one unwritten stretch is priced at.
        history_budget_percentage: 0.05,
        memory_enabled: false,
        ..Settings::default()
    };
    (dir, session, settings)
}

#[test]
fn undated_writer_selects_the_stretch_that_a_dated_fold_waits_to_print() {
    use crate::summary::stretch::write::{child, schedule, store};

    let (_dir, mut session, settings) = session_with_a_due_stretch();
    let db = session.db.clone().unwrap();
    let owner = session.key.clone();
    let mut dated = session.summary_rows().unwrap();
    assert!(dated
        .iter()
        .all(|row| row.start_date.is_none() && row.end_date.is_none()));
    session.date_summaries(&mut dated);
    assert!(dated
        .iter()
        .all(|row| row.start_date.is_some() && row.end_date.is_some()));
    session.render_head(&settings);
    assert!(session.take_stretch_check());
    assert!(!session.next_baseline.as_ref().unwrap().printed_once);
    let checked = schedule::check(&db, &owner, &session.stretch_plan(&settings), 1).unwrap();
    let schedule::Checked::Due { stretch, .. } = checked else {
        panic!("the undated writer owes the first stretch")
    };
    assert_eq!((stretch.first_sequence, stretch.last_sequence), (1, 1));
    let written = child::WriteOutcome::Written(child::Text {
        forms: [
            Some("Earlier work.".into()),
            None,
            None,
            Some("Work.".into()),
        ],
        form_tokens: [Some(3), None, None, Some(2)],
        model: "test/model".into(),
        child: None,
    });
    assert!(store::commit(&db, &owner.harness, &owner.session, &stretch, &written, 2).unwrap());
    session.render_head(&settings);
    let base = session.next_baseline.as_ref().unwrap();
    assert!(base.printed_once);
    assert_eq!(base.printed_stretches[0].stretch_index, 1);
    assert!(base.m0.contains("## 1-10 · 1970-01-01"), "{}", base.m0);
}

#[test]
fn marking_keeps_the_fold_byte_identical_and_writes_wait_for_a_later_fold() {
    use crate::summary::stretch::write::{child, store};

    let (_dir, mut session, settings) = session_with_a_due_stretch();
    let db = session.db.clone().unwrap();
    let owner = session.key.clone();
    let row = || {
        crate::summary::stretch::history_stretches(&db, &owner.harness, &owner.session)
            .unwrap()
            .remove(0)
    };
    let save = |word: &str, time| {
        let text = child::WriteOutcome::Written(child::Text {
            forms: [Some(format!("{word} work")), None, None, Some(word.into())],
            form_tokens: [Some(3), None, None, Some(1)],
            model: "test/model".into(),
            child: None,
        });
        assert!(store::commit(&db, &owner.harness, &owner.session, &row(), &text, time).unwrap());
    };

    let unwritten = session.render_head(&settings);
    session.baseline = session.next_baseline.take();
    assert!(!session.baseline.as_ref().unwrap().printed_once);
    session.fold_due = false;
    save("Old", 2);
    assert_eq!(session.render_head(&settings), unwritten);

    session.fold_due = true;
    let written = session.render_head(&settings);
    let baseline = session.next_baseline.take().unwrap();
    assert!(baseline.m0.contains("Old"));
    assert_eq!(baseline.printed_stretches.len(), 1);

    assert_eq!(crate::summary::mark_stretch_rewrites(&db, 3).unwrap(), 1);
    assert!(row().has_text());
    // No prior printing latch: the marked row must satisfy the all-texts rule.
    session.baseline = None;
    assert_eq!(session.render_head(&settings), written);
    let marked = session.next_baseline.take().unwrap();
    assert!(marked.printed_once);
    assert_eq!(marked.m0, baseline.m0);
    session.index_ready = true;
    let (view, _) = session.build(&settings, None, false, None);
    let view = view.expect("the first view serves the marked stretch");
    session.accept(view.clone());
    session.settle_unconfirmed(
        Some(&AppliedView::new(view.version, view.checksum.clone())),
        &[],
    );
    let served = session.baseline.clone().unwrap();
    assert_eq!(served.m0, marked.m0);
    session.take_stretch_check();
    let cache = session.head_summaries.clone().unwrap();
    let counts = session.summaries.counts().len();
    assert!(counts > 0);

    save("New", 4);
    assert!(!session.take_stretch_check());
    assert_eq!(session.latest.as_ref(), Some(&view));
    assert_eq!(session.render_head(&settings), written);
    assert!(Arc::ptr_eq(session.baseline.as_ref().unwrap(), &served));
    assert!(session
        .head_summaries
        .as_ref()
        .unwrap()
        .newer
        .items()
        .same(cache.newer.items()));
    assert_eq!(session.summaries.counts().len(), counts);
    assert_eq!(session.summaries.revision(), cache.summaries_revision);

    session.fold_due = true;
    session.render_head(&settings);
    let rebuilt = session.next_baseline.as_ref().unwrap();
    assert_eq!(rebuilt.printed_stretches.len(), 1);
    assert!(rebuilt.m0.contains("New"));
    assert!(!rebuilt.m0.contains("Old"));
}

fn spent_drain(session: &mut Session) {
    session.drain.spent = 500_000;
    session.drain.window_started_at = 1;
    session.drain.latch_since = 1;
    session.drain.failure_at = 1;
}

/// At the execute threshold a write waits even when no ordinary run can
/// start there (here the drain is spent), so it never competes with the
/// request the session is about to send.
#[test]
fn the_execute_threshold_holds_a_stretch_when_no_ordinary_run_can_start() {
    let settings = Settings::default();
    let threshold = (settings.execute_threshold_percentage * 1_000.0) as u64;
    let mut at = fixture(threshold, true);
    spent_drain(&mut at);
    assert!(!at.automatic_summary_startable(&settings));
    assert!(!at.stretch_write_admitted(&settings));
    // Control: the same session just under the threshold is admitted.
    let mut below = fixture(threshold - 1_000, true);
    spent_drain(&mut below);
    assert!(below.stretch_write_admitted(&settings));
}

/// The probe asks the drain on a copy. The real drain's latch is ended by
/// the request path's own check below the threshold, never by the probe.
#[test]
fn the_probe_leaves_the_drain_latch_to_the_request_path() {
    let settings = Settings::default();
    let mut session = fixture(1_000, false);
    session.drain.latch_since = 5;
    let before = session.drain.clone();
    assert!(session.stretch_write_admitted(&settings));
    assert_eq!(session.drain, before);
    assert!(session.summary_due(&settings).is_none());
    assert_eq!(session.drain.latch_since, 0);
}

/// The probe reads the wait for new history after a run that made no
/// progress without changing it: it neither forgets the wait nor spends
/// the one retry the force band allows.
#[test]
fn the_probe_leaves_the_no_progress_wait_unchanged() {
    let settings = Settings::default();
    let threshold = (settings.execute_threshold_percentage * 1_000.0) as u64;
    // Newer history than the run that made no progress: the request path
    // would forget the wait.
    let mut newer = fixture(threshold - 1_000, true);
    newer.no_progress = Some(("m1".into(), false));
    assert!(!newer.stretch_write_admitted(&settings));
    assert_eq!(newer.no_progress, Some(("m1".into(), false)));
    // The same history in the force band: the request path would spend its
    // one retry. The probe is asked directly, since a write never asks at
    // that usage.
    let force = (crate::pass::force_band(&settings) * 1_000.0) as u64 + 1_000;
    let mut same = fixture(force, true);
    let newest = crate::neutral::last_request_entry(same.index.entries())
        .unwrap()
        .mid
        .clone();
    same.no_progress = Some((newest.clone(), false));
    assert!(same
        .plan_automatic_summary(&settings, true, false)
        .is_some());
    assert_eq!(same.no_progress, Some((newest, false)));
}
