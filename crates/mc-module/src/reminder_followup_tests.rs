use super::*;
use cortexkit_role_compaction::part::{ToolPart, ToolStatus};
use cortexkit_role_llm_runner::send::{REASON_HANDOVER_FAILED, REASON_HOST_REFUSED};
use std::sync::atomic::Ordering;

const HALF_HOUR: u64 = 1_800_000;
const TOOLS: [u64; 5] = [60_000, 10_000, 1_000, 1_000, 1_000];

fn set_measurement(session: &mut Session, text_tokens: u64, outputs: &[u64]) {
    let mut task = text(1, "task");
    task.parts[0].tokens = Some(PartTokens::count(text_tokens));
    let entries = [task]
        .into_iter()
        .chain(outputs.iter().enumerate().map(|(i, tokens)| {
            let ordinal = i as u64 + 2;
            let tool = ToolPart::new(
                format!("c{ordinal}"),
                "read",
                json!({}),
                ToolStatus::Completed,
            );
            let mut part = Part::new("p", PartBody::Tool(tool)).with_tag(ordinal);
            part.tokens = Some(PartTokens::tool(1, *tokens));
            Entry::new(
                ordinal,
                format!("m{ordinal}"),
                Role::Assistant,
                ordinal,
                vec![part],
            )
        }));
    session.index = Index::default();
    session.index.extend_counted(entries, Some("test"));
}

async fn reduce_pass(session: &mut Session, client: &Client, settings: &Settings, rebuilt: bool) {
    session.resolve_expired_reminders(client).await;
    session.remind(client, settings, rebuilt, false).await;
}

fn templates(client: &Client) -> Vec<String> {
    client
        .sent
        .lock()
        .unwrap()
        .iter()
        .map(|request| {
            request
                .delivery_order()
                .unwrap()
                .unwrap()
                .template
                .unwrap()
                .id
        })
        .collect()
}

fn calls(client: &Client) -> usize {
    client.status_calls.lock().unwrap().len()
}

#[tokio::test]
async fn probe_g2_template_part_gone_is_never_sent_again() {
    assert_unread(
        Ok(SendReply::new(states::TEMPLATE_PART_GONE).with_slot("tag0")),
        "template_part_gone",
    )
    .await;
}

#[tokio::test]
async fn probe_g2_not_delivered_is_never_sent_again() {
    for reason in [
        REASON_HANDOVER_FAILED,
        "routing_refused",
        "withdrawn",
        "host_unavailable",
        "future_reason",
    ] {
        assert_unread(
            Ok(SendReply::new(states::NOT_DELIVERED).with_reason(reason)),
            reason,
        )
        .await;
    }
}

#[tokio::test]
async fn probe_g2_ceiling_expiry_loses_the_band_reminder_it_suppressed() {
    let (mut session, client, settings, clock) = session_on(Kind::Ceiling, true);
    reduce_pass(&mut session, &client, &settings, false).await;
    assert_eq!(Kind::Ceiling.sent(&client).len(), 1);
    assert!(Kind::Ordinary.sent(&client).is_empty());
    assert!(Kind::Ordinary.record(&session).is_null());

    set_measurement(&mut session, 35_000, &TOOLS);
    clock.set(DEADLINE + 1);
    status(&client, Ok(SendReply::new(states::EXPIRED)));
    reduce_pass(&mut session, &client, &settings, false).await;
    let sent = templates(&client);
    assert_eq!(
        sent.len(),
        2,
        "the expired ceiling no longer suppresses the ordinary urgent reminder: {sent:?}"
    );
    assert!(sent[1].starts_with("mc.ctx_reduce.urgent."), "{sent:?}");
}

async fn later_rebuild(reply: SendReply) -> Vec<String> {
    let (mut session, client, settings, clock) = session_on(Kind::Ordinary, true);
    set_measurement(&mut session, 80_000, &TOOLS);
    session.nudges.last_level = Some(nudges::Level::Firm);
    session.nudges.last_u = 40_000;
    reduce_pass(&mut session, &client, &settings, false).await;
    clock.set(T0 + 5 * 60_000);
    set_measurement(&mut session, 200_000, &TOOLS);
    reduce_pass(&mut session, &client, &settings, true).await;
    clock.set(DEADLINE + 1);
    status(&client, Ok(reply));
    set_measurement(&mut session, 70_000, &[60_000, 1_000, 1_000, 1_000]);
    reduce_pass(&mut session, &client, &settings, false).await;
    templates(&client)
}

#[tokio::test]
async fn probe_g2_restore_overwrites_a_later_rebuild() {
    let delivered = later_rebuild(receipt(delivered_as::STEP)).await;
    assert_eq!(delivered.len(), 2);
    assert!(delivered[0].starts_with("mc.ctx_reduce.again."));
    assert!(delivered[1].starts_with("mc.ctx_reduce.firm."));
    assert_eq!(
        later_rebuild(SendReply::new(states::EXPIRED)).await,
        delivered,
        "expiry must not overwrite the band's later rebuild baseline"
    );
}

#[tokio::test]
async fn probe_g2_restart_between_acceptance_and_save() {
    use crate::store::Store;
    for kind in Kind::ALL {
        let dir = scratch_dir("reminder-reserved-before-send");
        let path = dir.path().join("sessions.db");
        let (mut session, client, settings, clock) = session_on(kind, true);
        session.set_store(Some(Arc::new(Store::open(&path).unwrap())));
        let id = first_send(kind, &mut session, &client, &settings).await;
        let row = Store::open(&path).unwrap().load(&session.key).unwrap();
        let (mut restarted, _, _, _, _) = fixture();
        restarted.restore(row);
        assert_eq!(
            kind.record(&restarted)["send_id"],
            id,
            "{kind:?}: send id must already be in the pre-send save"
        );
        assert_eq!(kind.record(&restarted)["fate"], "unknown");
        restarted.restore_for_tools(&client).await;
        kind.pass(&mut restarted, &client, &settings, true).await;
        assert_eq!(
            kind.sent(&client).len(),
            1,
            "{kind:?}: the restart must not repeat a possibly accepted send"
        );
        assert_eq!(calls(&client), 0);

        clock.set(DEADLINE + 1);
        status(&client, Ok(SendReply::new(states::EXPIRED)));
        kind.pass(&mut restarted, &client, &settings, true).await;
        assert_eq!(calls(&client), 1);
        assert_eq!(kind.sent(&client).len(), 2);
    }
}

#[tokio::test]
async fn probe_g2_lost_send_answer() {
    for kind in Kind::ALL {
        let (mut session, client, settings, clock) = session_on(kind, true);
        client
            .send_refusals
            .lock()
            .unwrap()
            .push_back(ClientError::unanswered("session.send: reply lost"));
        let id = first_send(kind, &mut session, &client, &settings).await;
        assert_eq!(
            kind.record(&session)["send_id"],
            id,
            "{kind:?}: keep the possibly accepted send"
        );
        kind.pass(&mut session, &client, &settings, true).await;
        assert_eq!(
            kind.sent(&client).len(),
            1,
            "{kind:?}: an unanswered send still latches"
        );
        clock.set(DEADLINE + 1);
        status(
            &client,
            Err(ClientError::refused("unknown_send", "send never arrived")),
        );
        kind.pass(&mut session, &client, &settings, true).await;
        assert_eq!(calls(&client), 1);
        assert_eq!(kind.sent(&client).len(), 2);
    }
}

#[tokio::test]
async fn definite_refusal_restores_the_previous_record_and_keeps_the_reserved_counter() {
    use crate::store::Store;
    let dir = scratch_dir("reminder-definite-refusal");
    let store = Arc::new(Store::open(&dir.path().join("sessions.db")).unwrap());
    let kind = Kind::Keep;
    let (mut session, client, mut settings, _clock) = session_on(kind, true);
    settings.keep_min_recovery_percentage = 100.0;
    session.set_store(Some(Arc::clone(&store)));
    first_send(kind, &mut session, &client, &settings).await;
    let previous = kind.record(&session);
    session.conditions.last_prompt_tokens = Some(10_000);
    session.end_pressure_stay_below(&settings, Standing::Current);
    let key = session.key.clone();
    let before_send_store = Arc::clone(&store);
    *client.before_send.lock().unwrap() = Some(Box::new(move || {
        let row = before_send_store.load(&key).unwrap();
        let records = serde_json::to_value(row.reminder_records).unwrap();
        assert_eq!(
            records["keep"]["send_id"],
            format!("mc.ctx_keep:counter:{}", FIRST_SEND_NUMBER + 1),
            "save the new record before dispatching even when the runner will refuse it"
        );
        assert!(row.keep_requested);
        assert_eq!(row.reminder_counter, FIRST_SEND_NUMBER + 1);
    }));
    client
        .send_refusals
        .lock()
        .unwrap()
        .push_back(ClientError::refused("not_permitted", "blocked"));
    kind.pass(&mut session, &client, &settings, true).await;
    assert_eq!(kind.record(&session), previous);
    assert!(!session.keep_requested);
    assert_eq!(session.reminder_counter, FIRST_SEND_NUMBER + 1);
    let saved = store.load(&session.key).unwrap();
    assert_eq!(
        serde_json::to_value(saved.reminder_records).unwrap()["keep"],
        previous
    );
    assert!(!saved.keep_requested);
    assert_eq!(saved.reminder_counter, FIRST_SEND_NUMBER + 1);
}

#[tokio::test(start_paused = true)]
async fn observe_g5_hanging_lookup_costs_every_pass() {
    for kind in Kind::ALL {
        let (mut session, client, settings, clock) = session_on(kind, true);
        first_send(kind, &mut session, &client, &settings).await;
        let started = tokio::time::Instant::now();
        for attempt in 0..3 {
            let at = DEADLINE + 1 + attempt * HALF_HOUR;
            // Only the first pass in an interval pays the status deadline.
            clock.set(at);
            client
                .status_replies
                .lock()
                .unwrap()
                .push_back(StatusReply::Hold);
            kind.pass(&mut session, &client, &settings, true).await;
            clock.set(at + HALF_HOUR - 1);
            client
                .status_replies
                .lock()
                .unwrap()
                .push_back(StatusReply::Hold);
            kind.pass(&mut session, &client, &settings, true).await;
            assert_eq!(
                calls(&client),
                attempt as usize + 1,
                "{kind:?}: wait half an hour before asking again"
            );
            client.status_replies.lock().unwrap().clear();
        }
        assert_eq!(started.elapsed(), Duration::from_millis(1_500));
        assert_eq!(
            kind.record(&session)["fate"],
            "delivered",
            "{kind:?}: give up after three unknown outcomes"
        );
        clock.set(DEADLINE + 1 + 4 * HALF_HOUR);
        kind.pass(&mut session, &client, &settings, true).await;
        assert_eq!(calls(&client), 3);
        assert_eq!(kind.sent(&client).len(), 1);
    }
}

#[tokio::test]
async fn observe_not_delivered_host_refused_and_receiptless_finished() {
    for kind in Kind::ALL {
        for (result, terminal) in [
            (
                Ok(SendReply::new(states::NOT_DELIVERED).with_reason(REASON_HOST_REFUSED)),
                true,
            ),
            (
                Err(ClientError::refused("send_retracted", "withdrawn")),
                true,
            ),
            (
                Ok(SendReply::new(states::FINISHED).with_run_id("r1")),
                false,
            ),
            (Ok(SendReply::new(states::ACTIVE).with_run_id("r1")), false),
            (
                Ok(SendReply::new(states::PAUSED).with_pause_reason("reauth")),
                false,
            ),
            (
                Ok(SendReply::new(states::EXPIRED)
                    .with_delivered(Delivered::new(delivered_as::STEP).with_ref("row"))),
                true,
            ),
            (
                Ok(SendReply::new(states::PENDING)
                    .with_delivered(Delivered::new(delivered_as::UNKNOWN))),
                true,
            ),
        ] {
            let (mut session, client, settings, clock) = session_on(kind, true);
            first_send(kind, &mut session, &client, &settings).await;
            for attempt in 0..4 {
                clock.set(DEADLINE + 1 + attempt * HALF_HOUR);
                status(&client, result.clone());
                kind.pass(&mut session, &client, &settings, true).await;
                let expected = if terminal {
                    1
                } else {
                    (attempt + 1).min(3) as usize
                };
                assert_eq!(
                    calls(&client),
                    expected,
                    "{kind:?}: final answers are not checked again: {result:?}"
                );
                assert_eq!(
                    kind.sent(&client).len(),
                    1,
                    "{kind:?}: never override a refusal or repeat uncertain delivery: {result:?}"
                );
                assert_eq!(
                    kind.record(&session)["fate"],
                    if terminal || attempt >= 2 {
                        "delivered"
                    } else {
                        "unknown"
                    }
                );
            }
        }
    }
}

#[tokio::test]
async fn observe_durable_log_flags_suppress_for_good() {
    let kind = Kind::Ordinary;
    let (mut session, client, settings, clock) = session_on(kind, true);
    first_send(kind, &mut session, &client, &settings).await;
    clock.set(DEADLINE + 1);
    status(&client, Err(ClientError::new("connection lost")));
    let (_, logs) = crate::test_log::logged_async(session.resolve_expired_reminders(&client)).await;
    let message = "reminder delivery status is unknown";
    assert_eq!(logs.matches(message).count(), 1);

    let (mut restarted, _, _, _, _) = fixture();
    restarted.restore(session.durable());
    clock.set(DEADLINE + 1 + HALF_HOUR);
    status(&client, Err(ClientError::new("connection lost")));
    let (_, logs) =
        crate::test_log::logged_async(restarted.resolve_expired_reminders(&client)).await;
    assert_eq!(
        logs.matches(message).count(),
        1,
        "a restored row must not silence diagnostics in a new process"
    );

    client.status_epoch.fetch_add(1, Ordering::Relaxed);
    client
        .descriptions
        .lock()
        .unwrap()
        .push_back(Ok(json!({"capabilities": ["send_status", "cache_policy"]})));
    clock.set(DEADLINE + 1 + 2 * HALF_HOUR);
    status(&client, Err(ClientError::new("connection lost")));
    let (_, logs) =
        crate::test_log::logged_async(restarted.resolve_expired_reminders(&client)).await;
    assert_eq!(
        logs.matches(message).count(),
        1,
        "a new connection epoch gets its own diagnostic"
    );
}

async fn all_three_sends(session: &mut Session, client: &Client, settings: &Settings) {
    for text_tokens in [80_000, 0] {
        set_measurement(session, text_tokens, &TOOLS);
        session.remind(client, settings, false, false).await;
    }
    session.ask_for_keep_if_short(client, settings, 0).await;
    for kind in Kind::ALL {
        assert_eq!(
            kind.sent(client).len(),
            1,
            "one {kind:?} reminder is queued"
        );
    }
}

#[tokio::test]
async fn two_unread_reduce_reminders_rewind_newest_first() {
    let (mut session, client, settings, clock) = session_on(Kind::Ordinary, true);
    let starting_cadence = session.nudges.cadence();
    all_three_sends(&mut session, &client, &settings).await;
    assert_ne!(session.nudges.cadence(), starting_cadence);
    clock.set(DEADLINE + 1);
    status(&client, Ok(SendReply::new(states::EXPIRED)));
    status(&client, Ok(SendReply::new(states::EXPIRED)));
    status(&client, Ok(receipt(delivered_as::STEP)));
    session.resolve_expired_reminders(&client).await;
    assert_eq!(calls(&client), 3);
    assert_eq!(
        session.nudges.cadence(),
        starting_cadence,
        "undo the later ceiling before comparing the older ordinary cadence"
    );
    assert!(!session.nudges.ceiling_sent);
    assert!(session.keep_requested);
}

#[tokio::test(start_paused = true)]
async fn probe_g5_one_hanging_kind_does_not_hold_back_the_others() {
    let (mut session, client, settings, clock) = session_on(Kind::Ordinary, true);
    all_three_sends(&mut session, &client, &settings).await;
    clock.set(DEADLINE + 1);
    client
        .status_replies
        .lock()
        .unwrap()
        .push_back(StatusReply::Hold);
    status(&client, Ok(SendReply::new(states::EXPIRED)));
    status(&client, Ok(receipt(delivered_as::STEP)));
    let started = tokio::time::Instant::now();
    reduce_pass(&mut session, &client, &settings, false).await;
    assert_eq!(started.elapsed(), Duration::from_millis(500));
    assert_eq!(calls(&client), 3);
    assert_eq!(Kind::Ordinary.record(&session)["fate"], "unknown");
    assert_eq!(Kind::Keep.record(&session)["fate"], "delivered");
    assert_eq!(Kind::Ceiling.sent(&client).len(), 2);
}

#[tokio::test]
async fn keep_is_not_requested_when_a_refused_view_invalidates_the_index() {
    let dir = scratch_dir("reminder-refused-view");
    let (mut session, client, _, _, mut settings) = fixture();
    let clock = Clock;
    clock.set(T0);
    settings.clock_note = None;
    settings.keep_min_recovery_percentage = 100.0;
    with_summary(&mut session, dir.path(), "b");
    let entries = vec![text(1, "a"), text(2, "b"), text(3, "tail")];
    session.index.extend(entries.clone());
    *client.entries.lock().unwrap() = entries;
    *client.refuse.lock().unwrap() = true;
    let mut request = notice(&session, 1, session.index.cursor());
    request.conditions.last_prompt_tokens = Some(90_000);
    request.conditions.last_prompt_view = Some(0);
    session.notice(&client, &settings, request).await;
    assert_eq!(client.offered.lock().unwrap().len(), 1);
    assert!(
        !session.index_ready,
        "the refused cut requires reading the index again"
    );
    assert!(Kind::Keep.sent(&client).is_empty());
    assert!(session.keep_due.is_none());
    assert!(!session.swept_this_stay);
}

#[tokio::test]
async fn missed_status_logs_are_independent_for_all_kinds_in_one_session() {
    let (mut session, client, settings, clock) = session_on(Kind::Ordinary, true);
    all_three_sends(&mut session, &client, &settings).await;
    let message = "reminder delivery status is unknown";
    for (attempt, expected) in [(0, 3), (1, 0)] {
        clock.set(DEADLINE + 1 + attempt * HALF_HOUR);
        for _ in Kind::ALL {
            status(&client, Err(ClientError::new("connection lost")));
        }
        let (_, logs) =
            crate::test_log::logged_async(session.resolve_expired_reminders(&client)).await;
        assert_eq!(
            logs.matches(message).count(),
            expected,
            "each expired kind has its own log limit: {logs}"
        );
    }
}

#[tokio::test]
async fn unsupported_status_logs_are_independent_per_kind_and_per_connection() {
    let (mut session, client, settings, clock) = session_on(Kind::Ordinary, false);
    all_three_sends(&mut session, &client, &settings).await;
    clock.set(DEADLINE + 1);
    let message = "runner does not declare send_status";
    let (_, logs) = crate::test_log::logged_async(session.resolve_expired_reminders(&client)).await;
    assert_eq!(
        logs.matches(message).count(),
        3,
        "each expired kind has its own unsupported diagnostic"
    );
    let (_, logs) = crate::test_log::logged_async(session.resolve_expired_reminders(&client)).await;
    assert_eq!(logs.matches(message).count(), 0);

    client.status_epoch.fetch_add(1, Ordering::Relaxed);
    client
        .descriptions
        .lock()
        .unwrap()
        .push_back(Ok(json!({"capabilities": ["cache_policy"]})));
    let (_, logs) = crate::test_log::logged_async(session.resolve_expired_reminders(&client)).await;
    assert_eq!(logs.matches(message).count(), 3);
    assert_eq!(calls(&client), 0);
}
