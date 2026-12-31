use super::*;
use cortexkit_role_compaction::ride::RideCause;

#[path = "user_commands_wrapup_history_review_tests.rs"]
mod review;

const BELOW: u64 = 20_000;
const EXECUTE: u64 = 70_000;

fn chat(personal: bool, prompt: u64) -> (Session, Client, Settings) {
    let (mut session, client, mut settings) = ready();
    if personal {
        session.chat_scope = Some(crate::route::ChatScope::from_stamp(
            &crate::personal::tests::stamp(subc_protocol::scope::ScopeKind::Head, Some(true)),
        ));
    }
    settings.memory_enabled = false;
    settings.project_docs_enabled = false;
    session.conditions.last_prompt_tokens = Some(prompt);
    (session, client, settings)
}

async fn append(
    session: &mut Session,
    client: &Client,
    settings: &Settings,
    seq: u64,
    prompt: u64,
) {
    let ordinal = 24 + seq;
    let mut entry = text(ordinal, "keep going");
    entry.mid = format!("m{ordinal}");
    client.entries.lock().unwrap().push(entry.clone());
    let mut next = notice(session, seq, Some(cursor(&entry)));
    next.entries.push(entry);
    next.conditions.last_prompt_tokens = Some(prompt);
    next.applied_view = session.latest.as_ref().map(View::applied);
    next.conditions.last_prompt_view = session.latest.as_ref().map(|view| view.version);
    session.notice(client, settings, next).await;
}

fn history_changes(client: &Client) -> Vec<String> {
    let offers = client.offered.lock().unwrap();
    let mut previous = Vec::new();
    let mut changed = Vec::new();
    for view in offers.iter() {
        let history: Vec<_> = view.edits.iter().map(|edit| &edit.op).filter(|op| {
            matches!(op, EditOp::Insert { message, .. } if message.id == head::M0_ID || message.id == head::M1_ID)
                || matches!(op, EditOp::Cut { .. })
        }).collect();
        if history != previous {
            let cut = history.iter().find_map(|op| match op {
                EditOp::Cut { through } => Some(through.clone()),
                _ => None,
            });
            changed.push(cut.unwrap_or_else(|| "no cut".into()));
            previous = history;
        }
    }
    changed
}

async fn first_wrapup_result(session: &mut Session, client: &Client, settings: &Settings) {
    schedule(session, client, settings, 2).await;
    assert!(session.pending_wrapup_summary(settings).is_some());
    publish(session, client, settings, 1, 5).await;
    assert_eq!(session.summaries.len(), 1);
    assert!(session.wrapup_target.is_some());
    assert!(history_changes(client).is_empty());
}

#[tokio::test]
async fn refused_wrapup_release_keeps_the_new_host_compaction_floor() {
    let (mut session, client, settings) = chat(true, BELOW);
    first_wrapup_result(&mut session, &client, &settings).await;
    session.stop_wrapup_retry();
    *client.refuse.lock().unwrap() = true;
    *client.refusal.lock().unwrap() = Some(ViewRefusal::CutBeforeHostCompaction {
        compacted_through: "m23".into(),
    });
    session.offer_released_wrapup(&client, &settings).await;
    assert_eq!(history_changes(&client), ["m4"]);
    assert!(
        session.latest.is_none(),
        "the runner refused the offered view"
    );
    let durable = serde_json::to_value(session.durable()).unwrap();
    assert_eq!(
        durable["host_compaction"]["mid"], "m23",
        "rolling back the refused view must keep the app's own new boundary"
    );
    assert!(session
        .wrapup_target
        .as_ref()
        .is_some_and(|target| target.host));
    assert!(session.wrapup_retry.is_some());
    assert!(session.wrapup_timer_ready);
}

#[tokio::test]
async fn wrapup_changes_history_once_after_a_retry_succeeds() {
    let (mut session, client, settings) = chat(true, BELOW);
    first_wrapup_result(&mut session, &client, &settings).await;
    assert!(session.pending_wrapup_summary(&settings).is_some());
    session
        .summary_finished(
            &client,
            &settings,
            Err("transient provider failure".to_owned().into()),
            crate::summary::account_wait::now_ms(),
        )
        .await;
    session.offer_released_wrapup(&client, &settings).await;
    assert!(session.wrapup_target.is_some());
    let retry = session.wrapup_retry.as_ref().unwrap().next().unwrap();
    assert!(session
        .fire_wrapup_retry(&settings, retry, retry.at_ms)
        .is_some());
    publish(&mut session, &client, &settings, 5, 23).await;
    session.offer_released_wrapup(&client, &settings).await;
    assert!(session.wrapup_target.is_none());
    assert_eq!(history_changes(&client), ["m22"]);
}

#[tokio::test]
async fn wrapup_releases_a_short_retry_when_the_chat_needs_the_room() {
    let (mut session, client, settings) = chat(true, BELOW);
    first_wrapup_result(&mut session, &client, &settings).await;
    assert!(session.pending_wrapup_summary(&settings).is_some());
    session
        .summary_finished(
            &client,
            &settings,
            Err("transient provider failure".to_owned().into()),
            crate::summary::account_wait::now_ms(),
        )
        .await;
    assert!(history_changes(&client).is_empty());
    session.conditions.last_prompt_tokens = Some(99_000);
    session.offer_released_wrapup(&client, &settings).await;
    assert_eq!(history_changes(&client), ["m4"]);
}

#[tokio::test]
async fn wrapup_history_expiry_does_not_release_the_saved_summaries() {
    let (mut session, client, settings) = chat(true, BELOW);
    first_wrapup_result(&mut session, &client, &settings).await;
    assert!(session.pending_wrapup_summary(&settings).is_some());
    let expiry = RideRequest::new(
        vec![RideCause::CacheExpired],
        1_000,
        session.conditions.clone(),
    );
    assert!(session.ride(&settings, &expiry).is_none());
    assert!(history_changes(&client).is_empty());
}

#[tokio::test]
async fn wrapup_history_lands_on_changed_prefix_or_over_limit_rides() {
    for cause in [
        RideCause::ModelChange,
        RideCause::SurfaceChange,
        RideCause::OverLimit,
    ] {
        let (mut session, client, settings) = chat(true, BELOW);
        first_wrapup_result(&mut session, &client, &settings).await;
        assert!(session.pending_wrapup_summary(&settings).is_some());
        let ride = RideRequest::new(vec![cause], 1_000, session.conditions.clone())
            .with_request_tokens(99_001);
        let view = session
            .ride(&settings, &ride)
            .expect("the ride brings a view");
        assert_eq!(move_floor::cut_of(&view), Some("m4"));
        client.offered.lock().unwrap().push(view);
        assert_eq!(history_changes(&client), ["m4"]);
    }
}

#[tokio::test]
async fn wrapup_history_lands_in_the_force_band() {
    let (mut session, client, settings) = chat(true, BELOW);
    first_wrapup_result(&mut session, &client, &settings).await;
    assert!(session.pending_wrapup_summary(&settings).is_some());
    append(&mut session, &client, &settings, 1, 88_000).await;
    assert_eq!(history_changes(&client), ["m4"]);
}

#[tokio::test]
async fn wrapup_history_stays_out_of_an_ordinary_rebuild_with_drops_and_keeps() {
    let (mut session, client, settings) = chat(true, BELOW);
    let mut entries = session.index.entries().to_vec();
    entries[1].parts[0].tag = Some(2);
    session.index = Default::default();
    session.index.extend(entries);
    first_wrapup_result(&mut session, &client, &settings).await;
    assert!(session.pending_wrapup_summary(&settings).is_some());
    session.queued.insert(("m2".into(), "p".into()));
    let keep = [("m3".into(), "p".into())].into_iter().collect();
    let (view, _) = session.build(&settings, None, false, Some(&keep));
    let view = view.expect("the pass can build a view for the queued drop");
    assert!(view.edits.iter().any(|edit| match &edit.op {
        EditOp::Drop { mid, .. } | EditOp::Replace { mid, .. } => mid == "m2",
        _ => false,
    }));
    assert!(session.publish(&client, view).await);
    assert!(history_changes(&client).is_empty());
}

#[tokio::test]
async fn wrapup_history_an_available_explicit_flush_includes_saved_summaries() {
    let (mut session, client, settings) = chat(true, BELOW);
    first_wrapup_result(&mut session, &client, &settings).await;
    let p = super::super::preview(&mut session, &client, &settings, "flush").await;
    assert!(p.available, "{p:?}");
    let req = wire::ModuleRunRequest::new(
        super::super::preview_request(&session, "flush"),
        p.version,
        "wrapup-explicit-flush",
    );
    let answer = session.command_run(&client, &settings, &req).await.unwrap();
    assert_eq!(answer.outcome, "scheduled");
    assert_eq!(history_changes(&client), ["m4"]);
}

#[tokio::test]
async fn wrapup_history_no_new_summaries_does_not_change_the_prompt() {
    let (mut session, client, settings) = chat(true, BELOW);
    publish(&mut session, &client, &settings, 1, 5).await;
    assert!(session.summary_unshown);
    schedule(&mut session, &client, &settings, 2).await;
    assert!(session.pending_wrapup_summary(&settings).is_some());
    session
        .summary_finished(
            &client,
            &settings,
            Err(run::SummaryError::NothingToShow { until: 23 }),
            crate::summary::account_wait::now_ms(),
        )
        .await;
    assert!(session.wrapup_target.is_none());
    assert!(history_changes(&client).is_empty());
    assert!(session.summary_unshown, "the older summary still waits");
}

#[tokio::test]
async fn wrapup_history_changes_across_runs_and_notices() {
    for (prompt, runs, ending) in [
        (EXECUTE, 3, "finish"),
        (BELOW, 3, "finish"),
        (BELOW, 2, "stop"),
        (BELOW, 1, "fail"),
    ] {
        let (mut session, client, settings) = chat(true, prompt);
        schedule(&mut session, &client, &settings, 2).await;
        let ends = [5, 12, 23];
        let mut from = 1;
        for (i, until) in ends.into_iter().take(runs).enumerate() {
            if !session.summarizing {
                assert!(session.pending_wrapup_summary(&settings).is_some());
            }
            publish(&mut session, &client, &settings, from, until).await;
            assert_eq!(session.last_summary_ordinal(), Some(until - 1));
            assert!(
                history_changes(&client).is_empty(),
                "{prompt} {ending} run {}",
                i + 1
            );
            if i + 1 < runs {
                append(&mut session, &client, &settings, i as u64 + 1, prompt).await;
                assert!(
                    history_changes(&client).is_empty(),
                    "{prompt} {ending} notice {}",
                    i + 1
                );
            }
            from = until;
        }
        if ending == "stop" {
            session.stop_wrapup_retry();
        } else if ending == "fail" {
            assert!(session.pending_wrapup_summary(&settings).is_some());
            session
                .summary_finished(
                    &client,
                    &settings,
                    Err("provider failed".to_owned().into()),
                    crate::summary::account_wait::now_ms(),
                )
                .await;
        }
        session.offer_released_wrapup(&client, &settings).await;
        let expected = if ending == "fail" {
            Vec::new()
        } else {
            vec![format!("m{}", ends[runs - 1] - 1)]
        };
        assert_eq!(history_changes(&client), expected, "{prompt} {ending}");
        append(&mut session, &client, &settings, runs as u64, prompt).await;
        assert_eq!(history_changes(&client), expected);
    }
}

#[tokio::test]
async fn wrapup_history_fonso_waits_for_a_rebuild_but_a_personal_chat_flushes() {
    let (mut personal, personal_runner, settings) = chat(true, BELOW);
    let (mut fonso, fonso_runner, _) = chat(false, BELOW);
    for (session, client) in [
        (&mut personal, &personal_runner),
        (&mut fonso, &fonso_runner),
    ] {
        schedule(session, client, &settings, 2).await;
        for (i, (from, until)) in [(1, 5), (5, 12), (12, 23)].into_iter().enumerate() {
            if !session.summarizing {
                assert!(session.pending_wrapup_summary(&settings).is_some());
            }
            publish(session, client, &settings, from, until).await;
            assert!(history_changes(client).is_empty());
            if i < 2 {
                append(session, client, &settings, i as u64 + 1, BELOW).await;
                assert!(history_changes(client).is_empty());
            }
        }
        session.offer_released_wrapup(client, &settings).await;
    }
    assert_eq!(history_changes(&personal_runner), ["m22"]);
    assert!(history_changes(&fonso_runner).is_empty());
    let ride = RideRequest::new(
        vec![RideCause::ModelChange],
        1_000,
        fonso.conditions.clone(),
    );
    let view = fonso.ride(&settings, &ride).unwrap();
    fonso_runner.offered.lock().unwrap().push(view);
    assert_eq!(history_changes(&fonso_runner), ["m22"]);
}

async fn restart(
    session: Session,
    client: &Client,
    settings: &Settings,
    store: &Arc<crate::store::Store>,
) -> Session {
    let checkpoint = session.durable();
    restart_from(session, client, settings, store, checkpoint).await
}

async fn restart_from(
    session: Session,
    client: &Client,
    settings: &Settings,
    store: &Arc<crate::store::Store>,
    checkpoint: crate::store::Durable,
) -> Session {
    store.save(&session.key, &checkpoint).unwrap();
    let (_, _, mut route, mut setup, _) = fixture();
    route.chat_scope = session.chat_scope.clone().map(Arc::new);
    setup.newest = client.entries.lock().unwrap().last().map(cursor);
    setup.applied_view = session.latest.as_ref().map(View::applied);
    *client.applied.lock().unwrap() = Some({
        let mut applied = AppliedViewAnswer::new();
        applied.view = session.latest.clone();
        applied
    });
    let mut restarted = Session::new(&route, &setup, session.features, session.db.clone());
    restarted.set_store(Some(store.clone()));
    assert!(restarted.load_summaries());
    restarted.restore(store.load(&session.key).unwrap());
    restarted
        .setup(client, settings, &route, &setup, session.features)
        .await;
    restarted
}

#[tokio::test]
async fn wrapup_history_restart_during_and_after_a_stopped_wrapup_keeps_the_release_boundary() {
    let (mut session, client, settings) = chat(true, BELOW);
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(crate::store::Store::open(&dir.path().join("sessions.db")).unwrap());
    session.set_store(Some(store.clone()));
    session.db = Some(Arc::new(
        ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap(),
    ));
    first_wrapup_result(&mut session, &client, &settings).await;
    assert!(session.pending_wrapup_summary(&settings).is_some());
    let mut session = restart(session, &client, &settings, &store).await;
    assert!(history_changes(&client).is_empty());
    assert!(session.pending_wrapup_summary(&settings).is_some());
    publish(&mut session, &client, &settings, 5, 12).await;
    assert!(history_changes(&client).is_empty());
    session.stop_wrapup_retry();
    session.offer_released_wrapup(&client, &settings).await;
    assert_eq!(history_changes(&client), ["m11"]);
    assert!(session.wrapup_retry.as_ref().unwrap().stopped());

    let mut session = restart(session, &client, &settings, &store).await;
    session.wrapup_waiting_history(crate::summary::account_wait::now_ms());
    session.offer_released_wrapup(&client, &settings).await;
    assert_eq!(history_changes(&client), ["m11"]);
    assert!(session.wrapup_target.is_some());
    append(&mut session, &client, &settings, 1, BELOW).await;
    assert!(session.summarizing);
    publish(&mut session, &client, &settings, 12, 18).await;
    append(&mut session, &client, &settings, 2, BELOW).await;
    assert_eq!(history_changes(&client), ["m11"]);
    assert!(session.summarizing);
    publish(&mut session, &client, &settings, 18, 23).await;
    session.offer_released_wrapup(&client, &settings).await;
    assert_eq!(history_changes(&client), ["m11", "m22"]);

    let mut session = restart(session, &client, &settings, &store).await;
    session.offer_released_wrapup(&client, &settings).await;
    assert_eq!(history_changes(&client), ["m11", "m22"]);
}

#[tokio::test]
async fn wrapup_history_restart_recovers_a_final_summary_saved_before_its_view() {
    let (mut session, client, settings) = chat(true, BELOW);
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(crate::store::Store::open(&dir.path().join("sessions.db")).unwrap());
    session.set_store(Some(store.clone()));
    session.db = Some(Arc::new(
        ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap(),
    ));
    schedule(&mut session, &client, &settings, 2).await;
    assert!(session.pending_wrapup_summary(&settings).is_some());
    let checkpoint = session.durable();
    publish(&mut session, &client, &settings, 1, 23).await;
    assert!(session.wrapup_target.is_none());
    assert!(history_changes(&client).is_empty());

    let mut session = restart_from(session, &client, &settings, &store, checkpoint).await;
    session.settle_wrapup_status();
    session.offer_released_wrapup(&client, &settings).await;
    assert!(session.wrapup_target.is_none());
    assert_eq!(history_changes(&client), ["m22"]);
    session.offer_released_wrapup(&client, &settings).await;
    assert_eq!(history_changes(&client), ["m22"]);
}

#[tokio::test]
async fn wrapup_history_keeps_short_pauses_hidden_and_releases_at_ten_minutes() {
    use crate::summary::account_wait::now_ms;

    let (mut session, client, settings) = chat(true, BELOW);
    first_wrapup_result(&mut session, &client, &settings).await;
    let now = now_ms();
    let mut retry = serde_json::to_value(session.wrapup_retry.take().unwrap()).unwrap();
    for minutes in [1, 5, 10] {
        retry["next"] = json!({"at_ms": now + minutes * 60_000, "cause": "failure"});
        session.wrapup_retry = serde_json::from_value(retry.clone()).unwrap();
        session.wrapup_waiting_history(now);
        assert_eq!(
            session.wrapup_visible_summaries(),
            usize::from(minutes == 10)
        );
    }
    session.offer_released_wrapup(&client, &settings).await;
    assert_eq!(history_changes(&client), ["m4"]);
}

#[tokio::test]
async fn wrapup_history_undo_releases_only_surviving_summaries() {
    let (mut session, client, settings) = chat(true, BELOW);
    first_wrapup_result(&mut session, &client, &settings).await;
    assert!(session.pending_wrapup_summary(&settings).is_some());
    publish(&mut session, &client, &settings, 5, 12).await;
    assert!(history_changes(&client).is_empty());

    let mut undo = {
        let mut held = client.entries.lock().unwrap();
        held.truncate(8);
        notice(&session, 1, held.last().map(cursor))
    };
    undo.events
        .push(cortexkit_role_compaction::notice::Event::TranscriptChanged { from_ordinal: 9 });
    session.notice(&client, &settings, undo).await;
    assert_eq!(session.summaries.len(), 1);
    session.settle_wrapup_status();
    session.offer_released_wrapup(&client, &settings).await;
    assert_eq!(history_changes(&client), ["m4"]);
}

#[tokio::test]
async fn wrapup_history_a_removed_summary_releases_the_remaining_history() {
    let (mut session, client, settings) = chat(true, BELOW);
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
    session.db = Some(db.clone());
    first_wrapup_result(&mut session, &client, &settings).await;
    assert!(session.pending_wrapup_summary(&settings).is_some());
    publish(&mut session, &client, &settings, 5, 12).await;
    assert!(history_changes(&client).is_empty());
    assert_eq!(session.summaries.len(), 2);

    let deleted = db
        .with_connection(|conn| conn.execute("DELETE FROM compartments WHERE sequence = 1", []))
        .unwrap();
    assert_eq!(deleted, 1);
    session.summaries_missing = Some(vec![1]);
    let (view, _) = session.build(&settings, None, false, None);
    let view = view.expect("the view repairs the history after reloading the summaries");
    assert!(session.publish(&client, view).await);
    assert_eq!(session.summaries.len(), 1);
    assert_eq!(history_changes(&client), ["m4"]);
}

#[tokio::test]
async fn wrapup_history_end_respects_the_flush_thinking_hold() {
    let (mut session, client, settings) = chat(true, BELOW);
    session.conditions.rules.signed_parts = SignedParts::Bound;
    let thought: Part = serde_json::from_value(json!({
        "id":"r", "kind":"reasoning", "signed":true, "text_bytes":20000, "digest":""
    }))
    .unwrap();
    let mut step = Entry::new(25, "thinking", Role::Assistant, 25, vec![thought]);
    step.reasoning_tokens = Some(cortexkit_role_compaction::tokens::ReasoningTokens::new(
        5000, true,
    ));
    session.index.extend([step]);
    schedule(&mut session, &client, &settings, 3).await;
    assert!(session.pending_wrapup_summary(&settings).is_some());
    publish(&mut session, &client, &settings, 1, 23).await;
    assert!(session.wrapup_target.is_none());
    assert_eq!(session.flush_reason(&settings), Some("thinking_hold"));
    session.offer_released_wrapup(&client, &settings).await;
    assert!(history_changes(&client).is_empty());

    let ride = RideRequest::new(
        vec![RideCause::ModelChange],
        1_000,
        session.conditions.clone(),
    );
    let view = session.ride(&settings, &ride).unwrap();
    client.offered.lock().unwrap().push(view);
    assert_eq!(history_changes(&client), ["m22"]);
}

#[tokio::test]
async fn wrapup_history_waiting_for_an_account_releases_the_saved_history() {
    let (mut session, client, settings) = chat(true, BELOW);
    first_wrapup_result(&mut session, &client, &settings).await;
    assert!(session.pending_wrapup_summary(&settings).is_some());
    let now = crate::summary::account_wait::now_ms();
    session
        .summary_finished(
            &client,
            &settings,
            Err(run::SummaryError::AccountWait(wait_until(now + 600_000))),
            now,
        )
        .await;
    assert!(session.wrapup_target.is_some());
    assert!(session.pending_wrapup_summary(&settings).is_none());
    session.offer_released_wrapup(&client, &settings).await;
    assert_eq!(history_changes(&client), ["m4"]);
    session.stop_wrapup_retry();
    session.offer_released_wrapup(&client, &settings).await;
    assert_eq!(history_changes(&client), ["m4"]);
}

#[tokio::test]
async fn wrapup_history_a_refused_release_is_not_rebuilt_until_an_ordinary_ride() {
    let (mut session, client, settings) = chat(true, BELOW);
    first_wrapup_result(&mut session, &client, &settings).await;
    assert!(session.pending_wrapup_summary(&settings).is_some());
    session
        .summary_finished(
            &client,
            &settings,
            Err(run::SummaryError::NothingToShow { until: 23 }),
            crate::summary::account_wait::now_ms(),
        )
        .await;
    assert!(session.wrapup_target.is_none());
    *client.refuse.lock().unwrap() = true;
    session.offer_released_wrapup(&client, &settings).await;
    assert_eq!(client.offered.lock().unwrap().len(), 1);
    assert!(session.latest.is_none());
    assert!(session.summary_unshown);
    *client.refuse.lock().unwrap() = false;
    session.offer_released_wrapup(&client, &settings).await;
    assert_eq!(client.offered.lock().unwrap().len(), 1);
    let ride = RideRequest::new(
        vec![RideCause::ModelChange],
        1_000,
        session.conditions.clone(),
    );
    let view = session.ride(&settings, &ride).unwrap();
    assert_eq!(move_floor::cut_of(&view), Some("m4"));
    client.offered.lock().unwrap().push(view);
    assert_eq!(history_changes(&client), ["m4"]);
}
