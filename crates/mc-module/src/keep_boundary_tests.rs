use super::*;

fn history() -> [Entry; 4] {
    [
        text(1, "task"),
        assistant_text(2, "held"),
        assistant_text(3, "unneeded"),
        keep_call(4, "ctx_keep"),
    ]
}

async fn select_keep(session: &mut Session, client: &Client, settings: &Settings) {
    session
        .tool(
            client,
            settings,
            "ctx_keep",
            &serde_json::json!({"tags":"2", "note":"continue"}),
        )
        .await
        .unwrap();
}

fn offer_keep(session: &mut Session, settings: &Settings) -> View {
    let request = RideRequest::new(
        vec![RideCause::EffortChange],
        1000,
        session.conditions.clone(),
    );
    let view = session
        .ride(settings, &request)
        .expect("keep removes unneeded text");
    assert!(view_edits_message(&view, "unneeded"));
    assert!(session.pending_keep.is_none());
    view
}

#[tokio::test]
async fn keep_expiry_prevents_an_old_rollback_copy_from_reviving_its_selection() {
    let (mut original, client, _, _, settings) = fixture();
    original.index.extend(history());
    select_keep(&mut original, &client, &settings).await;
    let view = offer_keep(&mut original, &settings);
    let mut old = original.durable();
    assert!(old.unconfirmed[0].before.pending_keep.is_some());
    // Older checkpoints saved the selection in the rollback copy without
    // recording which call it belonged to.
    old.unconfirmed[0].before.pending_keep_after = None;
    old.keep_checkpoint = None;
    let (mut restarted, _, _, _, _) = fixture();
    restarted.restore(old);
    assert!(restarted.pending_keep.is_none());
    assert!(
        restarted.expire_legacy_keep(),
        "the rollback copy was the only old keep"
    );
    restarted.ride_undelivered(view.version);
    assert!(
        restarted.pending_keep.is_none(),
        "a later refusal cannot bring back the expired keep"
    );
}

#[tokio::test]
async fn keep_restored_for_tools_waits_for_a_call_beyond_the_indexed_tip() {
    let (mut session, client, _, _, _) = fixture();
    let mut old = session.durable();
    old.pending_keep = Some([("held".to_owned(), "p".to_owned())].into());
    assert!(old.keep_checkpoint.is_none());
    session.restore(old);
    *client.entries.lock().unwrap() = history().to_vec();
    session.restore_for_tools(&client).await;
    assert!(session.index_ready);
    assert!(session.ready_keep(true).is_none());
    session.index.extend([keep_call(5, "ctx_keep")]);
    assert!(
        session.ready_keep(false).is_some(),
        "tool restore had to record the old index tip"
    );
}

#[tokio::test]
async fn keep_survives_an_undo_after_its_unindexed_wait_tip() {
    let (mut session, client, _, _, settings) = fixture();
    let prefix = [
        text(1, "task"),
        assistant_text(2, "held"),
        assistant_text(3, "tip"),
    ];
    session.index.extend(prefix.clone());
    select_keep(&mut session, &client, &settings).await;
    session.index.extend([assistant_text(4, "undone")]);

    let tail = assistant_text(4, "replacement");
    *client.entries.lock().unwrap() = prefix.into_iter().chain([tail.clone()]).collect();
    let mut request = notice(&session, 1, Some(cursor(&tail)));
    request.entries = vec![tail];
    request
        .events
        .push(Event::TranscriptChanged { from_ordinal: 4 });
    session.notice(&client, &settings, request).await;
    assert!(session.index_ready);
    assert!(
        session.pending_keep.is_some(),
        "undo after the tip leaves the wait in place"
    );
    assert!(session.ready_keep(false).is_none());
    session.index.extend([keep_call(5, "ctx_keep")]);
    assert!(session.ready_keep(false).is_some());
}

#[tokio::test]
async fn keep_defers_its_undo_tip_check_until_a_successful_read_even_across_restart() {
    let (mut session, client, route, mut setup, settings) = fixture();
    let prefix = [text(1, "task"), assistant_text(2, "held")];
    session.index.extend(
        prefix
            .clone()
            .into_iter()
            .chain([assistant_text(3, "old tip")]),
    );
    select_keep(&mut session, &client, &settings).await;
    let replacement = [
        assistant_text(3, "replacement tip"),
        keep_call(4, "ctx_keep"),
    ];
    client
        .pages
        .lock()
        .unwrap()
        .push_back(Err(crate::client::ClientError::new("read unavailable")));
    let mut request = notice(&session, 1, replacement.last().map(cursor));
    request
        .events
        .push(Event::TranscriptChanged { from_ordinal: 3 });
    session.notice(&client, &settings, request).await;
    assert!(!session.index_ready);
    assert!(
        session.pending_keep.is_some(),
        "an unavailable read cannot confirm the tip is gone"
    );

    let saved = serde_json::to_vec(&session.durable()).unwrap();
    let (mut restarted, _, _, _, _) = fixture();
    restarted.restore(serde_json::from_slice(&saved).unwrap());
    setup.newest = replacement.last().map(cursor);
    *client.entries.lock().unwrap() = prefix.into_iter().chain(replacement).collect();
    restarted
        .setup(&client, &settings, &route, &setup, restarted.features)
        .await;
    assert!(restarted.index_ready);
    assert!(
        restarted.pending_keep.is_none(),
        "the restored tip check found the replaced message"
    );
}

#[tokio::test]
async fn keep_does_not_follow_the_same_tool_part_in_a_replacement_message() {
    let (mut session, client, route, mut setup, settings) = fixture();
    let mut entries = history();
    session.index.extend(entries.clone());
    select_keep(&mut session, &client, &settings).await;
    let saved = session.durable();
    entries[3] = Entry::new(
        4,
        "different message",
        Role::Assistant,
        4,
        entries[3].parts.clone(),
    );
    setup.newest = entries.last().map(cursor);
    *client.entries.lock().unwrap() = entries.to_vec();
    session.restore(saved);
    session
        .setup(&client, &settings, &route, &setup, session.features)
        .await;
    assert!(session.index_ready);
    assert!(
        session.pending_keep.is_none(),
        "the same part id at the same ordinal is not enough"
    );
}

#[tokio::test]
async fn keep_waiting_after_an_old_call_is_not_ready_if_that_call_disappears() {
    let (mut session, client, _, _, settings) = fixture();
    session.index.extend(history());
    session.handled_keep_call = KeepCall::latest(&session.index);
    select_keep(&mut session, &client, &settings).await;
    assert!(matches!(
        session.pending_keep_after,
        Some(KeepWait::After { .. })
    ));
    session.index.truncate(4);
    session
        .index
        .extend([assistant_text(4, "replacement"), keep_call(5, "ctx_keep")]);
    // Before the next notice reconciles the index, a ride must not use a
    // newer call as proof that the original branch still exists.
    assert!(session.ready_keep(false).is_none());
}

#[tokio::test]
async fn keep_does_not_use_the_old_call_when_replacement_history_passes_its_wait_floor() {
    for changed in [false, true] {
        let (mut session, client, _, _, settings) = fixture();
        let mut entries = history().to_vec();
        entries.extend([text(5, "fifth"), text(6, "sixth"), text(7, "seventh")]);
        session.index.extend(entries.clone());
        session.handled_keep_call = KeepCall::latest(&session.index);
        select_keep(&mut session, &client, &settings).await;
        assert!(session.ready_keep(false).is_none());

        let suffix_from = if changed {
            entries.truncate(5);
            entries.extend([text(6, "new sixth"), text(7, "new seventh")]);
            5
        } else {
            7
        };
        entries.push(text(8, "eighth"));
        *client.entries.lock().unwrap() = entries.clone();
        let mut request = notice(&session, 1, entries.last().map(cursor));
        request.entries = entries[suffix_from..].to_vec();
        if changed {
            request
                .events
                .push(Event::TranscriptChanged { from_ordinal: 6 });
        }
        session.notice(&client, &settings, request).await;
        assert!(session.index_ready);
        assert_eq!(
            session.pending_keep.is_some(),
            changed,
            "only the changed suffix must wait for a new call"
        );
        if changed {
            assert!(client.offered.lock().unwrap().is_empty());
            session.index.extend([keep_call(9, "ctx_keep")]);
            assert!(session.ready_keep(false).is_some());
        }
    }
}

#[tokio::test]
async fn refused_keep_retries_at_the_call_it_used_even_if_it_had_waited_for_that_call() {
    let (mut session, client, _, _, settings) = fixture();
    session.index.extend(history());
    session.handled_keep_call = KeepCall::latest(&session.index);
    select_keep(&mut session, &client, &settings).await;
    assert!(session.ready_keep(false).is_none());
    session.index.extend([keep_call(5, "ctx_keep")]);
    let view = offer_keep(&mut session, &settings);
    session.ride_undelivered(view.version);
    assert!(
        session.ready_keep(false).is_some(),
        "retry does not wait for another call after refusal"
    );
    session.index.extend([keep_call(6, "ctx_keep")]);
    assert!(
        session.ready_keep(false).is_none(),
        "retry cannot follow a later keep call"
    );
}

#[tokio::test]
async fn a_rollback_copy_forgets_a_selected_part_that_left_the_transcript() {
    let (mut session, client, _, _, settings) = fixture();
    session.index.extend(history());
    select_keep(&mut session, &client, &settings).await;
    let view = offer_keep(&mut session, &settings);
    // The call survives the change, the message it chose does not.
    session.note_keep_transcript_change(2);
    session.index.truncate(2);
    session.index.extend([
        assistant_text(2, "replacement"),
        assistant_text(3, "unneeded"),
        keep_call(4, "ctx_keep"),
    ]);
    session.note_keep_index();
    session.ride_undelivered(view.version);
    assert!(session.pending_keep.is_none());
    assert!(session.pending_keep_after.is_none());
}

#[tokio::test]
async fn a_rollback_copy_keeps_the_selected_parts_that_are_still_there() {
    let (mut session, client, _, _, settings) = fixture();
    session.index.extend(history());
    session
        .tool(
            &client,
            &settings,
            "ctx_keep",
            &serde_json::json!({"tags":"1-2", "note":"continue"}),
        )
        .await
        .unwrap();
    let selected = session.pending_keep.clone().unwrap();
    let view = offer_keep(&mut session, &settings);
    session.note_keep_transcript_change(2);
    session.index.truncate(2);
    session.index.extend([
        assistant_text(2, "replacement"),
        assistant_text(3, "unneeded"),
        keep_call(4, "ctx_keep"),
    ]);
    session.note_keep_index();
    session.ride_undelivered(view.version);
    let kept = session.pending_keep.clone().expect("one part is left");
    assert!(!kept.is_empty() && kept.len() < selected.len());
    assert!(kept.iter().all(|(mid, _)| mid == "task"), "{kept:?}");
}

#[tokio::test]
async fn keep_forgets_a_selected_part_that_is_no_longer_sent() {
    let (mut session, client, _, _, settings) = fixture();
    session.index.extend(history());
    select_keep(&mut session, &client, &settings).await;
    let mut held = assistant_text(2, "held");
    held.parts[0].omitted = true;
    session.index.truncate(2);
    session.index.extend([
        held,
        assistant_text(3, "unneeded"),
        keep_call(4, "ctx_keep"),
    ]);
    session.note_keep_index();
    assert!(session.pending_keep.is_none());
}

#[tokio::test]
async fn an_empty_keep_selection_survives_a_look_at_the_transcript() {
    let (mut session, _, _, _, _) = fixture();
    session.index.extend(history());
    session.pending_keep = Some(BTreeSet::new());
    session.pending_keep_after = None;
    session.note_keep_index();
    assert_eq!(session.pending_keep, Some(BTreeSet::new()));
}

#[tokio::test]
async fn keep_waits_until_its_undo_check_is_done() {
    let (mut session, client, _, _, settings) = fixture();
    let [task, held, unneeded, call] = history();
    session.index.extend([task, held, unneeded]);
    select_keep(&mut session, &client, &settings).await;
    session.note_keep_transcript_change(3);
    session.index.extend([call]);
    assert!(
        session.ready_keep(false).is_none(),
        "the undo could have taken the message the wait began at"
    );
    session.note_keep_index();
    assert!(session.ready_keep(false).is_some());
}
