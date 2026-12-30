use super::*;

fn tag(session: &mut Session, ordinal: usize) {
    let mut entries = session.index.entries().to_vec();
    entries[ordinal - 1].parts[0].tag = Some(ordinal as u64);
    session.index = Default::default();
    session.index.extend(entries);
}

fn queued_drop(session: &mut Session, ordinal: u64) {
    session.queued.insert((format!("m{ordinal}"), "p".into()));
}

fn summary_head(view: &View) -> Vec<&EditOp> {
    view.edits
        .iter()
        .map(|edit| &edit.op)
        .filter(|op| matches!(op, EditOp::Insert { message, .. } if message.id == head::M0_ID || message.id == head::M1_ID))
        .collect()
}

fn apply(client: &Client, session: &mut Session, view: &View) {
    client
        .applied
        .lock()
        .unwrap()
        .get_or_insert_with(AppliedViewAnswer::new)
        .view = Some(view.clone());
    session.settle_unconfirmed(Some(&view.applied()), &[]);
    session.conditions.last_prompt_view = Some(view.version);
}

async fn chat_with_head() -> (Session, Client, Settings, View) {
    let (mut session, client, settings) = chat(true, BELOW);
    tag(&mut session, 16);
    publish(&mut session, &client, &settings, 1, 5).await;
    let initial = session.build(&settings, None, false, None).0.unwrap();
    assert_eq!(move_floor::cut_of(&initial), Some("m4"));
    assert!(session.publish(&client, initial.clone()).await);
    apply(&client, &mut session, &initial);
    schedule(&mut session, &client, &settings, 2).await;
    assert!(session.pending_wrapup_summary(&settings).is_some());
    (session, client, settings, initial)
}

#[tokio::test]
async fn wrapup_history_an_admitted_summary_stays_in_an_ordinary_drop_view() {
    let (mut session, client, settings, initial) = chat_with_head().await;
    session.conditions.last_prompt_tokens = Some(88_000);
    publish(&mut session, &client, &settings, 5, 12).await;
    let shown = client.offered.lock().unwrap().last().unwrap().clone();
    assert_eq!(move_floor::cut_of(&shown), Some("m11"));
    assert_ne!(summary_head(&shown), summary_head(&initial));
    apply(&client, &mut session, &shown);
    session.conditions.last_prompt_tokens = Some(BELOW);
    assert!(session.pending_wrapup_summary(&settings).is_some());
    publish(&mut session, &client, &settings, 12, 16).await;
    assert_eq!(session.last_summary_ordinal(), Some(15));

    queued_drop(&mut session, 16);
    let dropped = session
        .build(&settings, None, false, None)
        .0
        .expect("a view for the drop");
    assert_eq!(
        move_floor::cut_of(&dropped),
        Some("m11"),
        "an ordinary delta still replaces exactly the raw history the runner stopped serving"
    );
    assert_eq!(summary_head(&dropped), summary_head(&shown));
}

#[tokio::test]
async fn wrapup_history_refused_stop_does_not_spend_a_second_flush_on_the_same_summary() {
    let (mut session, client, settings) = chat(true, BELOW);
    first_wrapup_result(&mut session, &client, &settings).await;
    *client.refuse.lock().unwrap() = true;
    session.stop_wrapup_retry();
    session.offer_released_wrapup(&client, &settings).await;
    assert_eq!(client.offered.lock().unwrap().len(), 1);
    assert!(session.latest.is_none());

    *client.refuse.lock().unwrap() = false;
    session.stop_wrapup_retry();
    session.offer_released_wrapup(&client, &settings).await;
    assert_eq!(
        client.offered.lock().unwrap().len(),
        1,
        "stopping again must not offer the same history a second time"
    );
    assert!(session.latest.is_none());
}

#[tokio::test]
async fn wrapup_history_an_independent_view_consumes_the_need_for_a_pending_flush() {
    let (mut session, client, settings) = chat(true, BELOW);
    tag(&mut session, 13);
    first_wrapup_result(&mut session, &client, &settings).await;
    session.stop_wrapup_retry();
    assert!(session.wrapup_flush_pending());
    let ride = RideRequest::new(
        vec![RideCause::ModelChange],
        1_000,
        session.conditions.clone(),
    );
    let shown = session.ride(&settings, &ride).unwrap();
    assert_eq!(move_floor::cut_of(&shown), Some("m4"));
    apply(&client, &mut session, &shown);

    queued_drop(&mut session, 13);
    session.offer_released_wrapup(&client, &settings).await;
    assert!(
        client.offered.lock().unwrap().is_empty(),
        "the already-shown summary must not flush unrelated queued work"
    );
    assert!(!session.wrapup_flush_pending());
    assert!(session.queued.contains(&("m13".into(), "p".into())));
}

#[tokio::test]
async fn wrapup_history_an_old_checkpoint_admits_its_saved_rows_but_not_the_next_run() {
    let (mut session, client, settings) = chat(true, BELOW);
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(crate::store::Store::open(&dir.path().join("sessions.db")).unwrap());
    session.set_store(Some(store.clone()));
    session.db = Some(Arc::new(
        ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap(),
    ));
    first_wrapup_result(&mut session, &client, &settings).await;
    let mut checkpoint = session.durable();
    checkpoint.wrapup_history = None;
    let mut session = restart_from(session, &client, &settings, &store, checkpoint).await;
    assert_eq!(session.wrapup_visible_summaries(), 1);
    assert!(session.pending_wrapup_summary(&settings).is_some());
    publish(&mut session, &client, &settings, 5, 12).await;
    assert_eq!(session.last_summary_ordinal(), Some(11));
    let view = session.build(&settings, None, false, None).0.unwrap();
    assert_eq!(
        move_floor::cut_of(&view),
        Some("m4"),
        "only the legacy row may land in the ordinary view"
    );
}

#[tokio::test]
async fn wrapup_history_restoring_an_older_store_drops_the_future_release_mark() {
    let (mut session, client, settings) = chat(true, BELOW);
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(crate::store::Store::open(&dir.path().join("sessions.db")).unwrap());
    session.set_store(Some(store.clone()));
    let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
    session.db = Some(db.clone());
    first_wrapup_result(&mut session, &client, &settings).await;
    session.stop_wrapup_retry();
    assert!(session.wrapup_flush_pending());
    assert!(
        session.latest.is_none(),
        "the runner never received the new summary"
    );
    let deleted = db
        .with_connection(|conn| conn.execute("DELETE FROM compartments", []))
        .unwrap();
    assert_eq!(deleted, 1);
    let session = restart(session, &client, &settings, &store).await;
    assert!(session.summaries.is_empty());
    assert!(session.cut.is_none());
    assert!(
        !session.wrapup_flush_pending(),
        "the cutoff saved after the database backup is no longer valid"
    );
    assert!(!session.wrapup_history_ahead_of_store());
}

#[tokio::test]
async fn wrapup_history_a_picture_ride_uses_the_summary_and_strips_another_picture() {
    use cortexkit_role_compaction::media::{MediaCount, MediaLimit, MediaLimits, MediaOver};
    use cortexkit_role_compaction::part::FileMedia;

    let (mut session, client, settings) = chat(true, BELOW);
    let mut entries = session.index.entries().to_vec();
    for ordinal in [1, 5, 23] {
        entries[ordinal - 1].parts.push(Part::new(
            "picture",
            PartBody::File(FileMedia::inline("image/png", Some(10_000))),
        ));
    }
    session.index = Default::default();
    session.index.extend(entries);
    session.conditions.rules.media = Some(MediaLimits::new().with_count(MediaCount::new(1, None)));
    first_wrapup_result(&mut session, &client, &settings).await;
    assert!(session.pending_wrapup_summary(&settings).is_some());
    let ride = RideRequest::new(
        vec![RideCause::MediaOverLimit],
        1_000,
        session.conditions.clone(),
    )
    .with_media_over(
        Some(vec![MediaOver::new(MediaLimit::Count, Some(1), Some(3))]),
        true,
    );
    let view = session
        .ride(&settings, &ride)
        .expect("the picture request can be retried");
    assert_eq!(move_floor::cut_of(&view), Some("m4"));
    assert!(view.edits.iter().any(|edit| matches!(&edit.op,
        EditOp::Replace { mid, part, .. } | EditOp::Drop { mid, part: Some(part) } if mid == "m5" && part == "picture")));
    assert!(!view.edits.iter().any(|edit| matches!(&edit.op,
        EditOp::Replace { mid, part, .. } | EditOp::Drop { mid, part: Some(part) } if mid == "m23" && part == "picture")));
}

#[tokio::test]
async fn wrapup_history_reaches_the_floor_for_history_without_numbers() {
    let (mut session, client, settings) = chat(true, BELOW);
    first_wrapup_result(&mut session, &client, &settings).await;
    assert!(session.pending_wrapup_summary(&settings).is_some());
    session.numbers_refused = Some(MoveFloor {
        ordinal: 3,
        mid: "m3".into(),
    });
    assert!(session.numbers_view_due());
    append(&mut session, &client, &settings, 1, BELOW).await;
    assert_eq!(
        history_changes(&client),
        ["m4"],
        "the repaired cut must cover the numberless history during wrap-up"
    );
}

async fn pressured_publication(provider_refused: bool) {
    let (mut session, client, settings) = chat(true, BELOW);
    schedule(&mut session, &client, &settings, 2).await;
    assert!(session.pending_wrapup_summary(&settings).is_some());
    let usable = pass::usable_window(&session.conditions);
    let raw = session
        .size_served_request(std::iter::empty(), 0)
        .prompt_tokens;
    let fixed = (usable + 1).checked_sub(raw).unwrap();
    if provider_refused {
        let ride = RideRequest::new(
            vec![RideCause::OverLimit],
            1_000,
            session.conditions.clone(),
        )
        .with_request_tokens(usable + 1);
        assert!(
            session.ride(&settings, &ride).is_none(),
            "there is nothing removable until the summary lands"
        );
        assert!(session.refused_request_over());
    } else {
        session.conditions.last_prompt_tokens = Some(usable + 1);
        assert!(pass::in_force_band(&session.pressure(), &settings));
        assert!(
            !session.refused_request_over(),
            "the force-band reading must be the only exception"
        );
    }
    publish(&mut session, &client, &settings, 1, 5).await;
    assert!(
        session.wrapup_target.is_some(),
        "the chat has not reached the wrap-up boundary"
    );
    assert_eq!(session.last_summary_ordinal(), Some(4));
    assert_eq!(
        history_changes(&client),
        ["m4"],
        "the next request takes the summary before wrap-up ends"
    );
    let offered = client.offered.lock().unwrap();
    let sent = session.size_served_request(offered[0].edits.iter().map(|edit| &edit.op), fixed);
    assert!(
        sent.prompt_tokens < usable,
        "the rebuilt request fits, rather than retrying the same oversized prompt: {} >= {usable}",
        sent.prompt_tokens
    );
    drop(offered);
    assert!(!session.refused_request_over());
}

#[tokio::test]
async fn wrapup_history_a_provider_refusal_is_answered_by_the_first_summary() {
    pressured_publication(true).await;
}

#[tokio::test]
async fn wrapup_history_a_force_band_publication_makes_the_next_request_fit() {
    pressured_publication(false).await;
}

#[tokio::test]
async fn wrapup_history_rebuild_reads_the_new_delta_when_the_visibility_cutoff_moves() {
    let (mut session, client, settings, initial) = chat_with_head().await;
    publish(&mut session, &client, &settings, 5, 12).await;
    assert_eq!(session.last_summary_ordinal(), Some(11));
    let (ops, cut) =
        session.history_ops_through(&settings, false, session.wrapup_visible_summaries());
    assert_eq!(cut, Some(4));
    assert!(ops
        .iter()
        .any(|op| matches!(op, EditOp::Insert { message, .. } if message.id == head::M1_ID)));
    assert!(session.head_summaries.is_some());
    session.stop_wrapup_retry();
    let refreshed = session.build(&settings, None, false, None).0.unwrap();
    assert_eq!(move_floor::cut_of(&refreshed), Some("m11"));
    assert_ne!(
        summary_head(&refreshed),
        summary_head(&initial),
        "m1 must actually show the now-visible summary before the raw messages are cut"
    );
}

#[tokio::test]
async fn wrapup_history_an_ordinary_view_keeps_the_unshown_summary_indicator() {
    let (mut session, client, settings, initial) = chat_with_head().await;
    publish(&mut session, &client, &settings, 5, 12).await;
    assert!(session.summary_unshown);
    queued_drop(&mut session, 16);
    let dropped = session.build(&settings, None, false, None).0.unwrap();
    assert_eq!(summary_head(&dropped), summary_head(&initial));
    assert!(
        session.next_baseline.is_some(),
        "the rebuild did render a head"
    );
    assert!(session.publish(&client, dropped).await);
    assert!(
        session.summary_unshown,
        "the ordinary view did not show the held summary"
    );
}

#[tokio::test]
async fn wrapup_history_a_notice_admits_a_brief_pause_without_asking_for_a_flush() {
    let (mut session, client, settings) = chat(true, BELOW);
    first_wrapup_result(&mut session, &client, &settings).await;
    let now = crate::summary::account_wait::now_ms();
    let mut retry = serde_json::to_value(session.wrapup_retry.take().unwrap()).unwrap();
    retry["next"] = json!({"at_ms": now + 30_000, "cause": "failure"});
    session.wrapup_retry = serde_json::from_value(retry).unwrap();
    assert_eq!(session.wrapup_visible_summaries(), 0);
    append(&mut session, &client, &settings, 1, BELOW).await;
    assert!(!session.wrapup_flush_pending());
    assert_eq!(history_changes(&client), ["m4"], "the notice's first-head rebuild can now use a saved summary even though the retry did not ask for a flush");
}
