use super::*;
use crate::client::ClientError;
use crate::nudges;
use cortexkit_role_compaction::tokens::PartTokens;
use cortexkit_role_llm_runner::errors;
use cortexkit_role_llm_runner::send::{delivered_as, states, Delivered};
use serde_json::json;
use std::time::Duration;

#[path = "reminder_followup_tests.rs"]
mod reminder_followup_tests;

const T0: u64 = 1_795_042_320_000;
const FIRST_SEND_NUMBER: u64 = T0 + 1;
const DEADLINE: u64 = T0 + 1_800_000;

#[derive(Clone)]
pub(super) enum StatusReply {
    Reply(Box<Result<SendReply, ClientError>>),
    Hold,
}

impl StatusReply {
    fn reply(result: Result<SendReply, ClientError>) -> Self {
        Self::Reply(Box::new(result))
    }
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Ordinary,
    Ceiling,
    Keep,
}

impl Kind {
    const ALL: [Self; 3] = [Self::Ordinary, Self::Ceiling, Self::Keep];

    fn key(self) -> &'static str {
        match self {
            Self::Ordinary => nudges::REMINDER_KIND,
            Self::Ceiling => nudges::CEILING_KIND,
            Self::Keep => nudges::KEEP_KIND,
        }
    }

    fn entries(self) -> Vec<Entry> {
        let mut entries = reminder_delivery_tests::ceiling_transcript();
        match self {
            Self::Ordinary => {
                // Add user text so the same tool outputs occupy a smaller share of the tail's tokens.
                entries[0].parts[0].tokens = Some(PartTokens::count(80_000));
                entries
            }
            Self::Ceiling => entries,
            Self::Keep => vec![text(1, "task")],
        }
    }

    fn record(self, session: &Session) -> Value {
        let name = match self {
            Self::Ordinary => "ordinary",
            Self::Ceiling => "ceiling",
            Self::Keep => "keep",
        };
        serde_json::to_value(&session.reminder_records).unwrap()[name].clone()
    }

    fn sent(self, client: &Client) -> Vec<SendRequest> {
        client
            .sent
            .lock()
            .unwrap()
            .iter()
            .filter(|request| {
                request
                    .delivery_order()
                    .unwrap()
                    .unwrap()
                    .dedupe_key
                    .as_deref()
                    == Some(self.key())
            })
            .cloned()
            .collect()
    }

    async fn pass(
        self,
        session: &mut Session,
        client: &Client,
        settings: &Settings,
        pressure: bool,
    ) {
        match self {
            Self::Keep => {
                // Simulate a rebuild that reclaimed no tokens under pressure, or enough to skip the reminder.
                session.resolve_expired_reminders(client).await;
                session
                    .ask_for_keep_if_short(client, settings, if pressure { 0 } else { 100_000 })
                    .await;
            }
            _ => {
                if !pressure {
                    session.queued = session
                        .index
                        .entries()
                        .iter()
                        .flat_map(|entry| {
                            entry
                                .parts
                                .iter()
                                .map(|part| (entry.mid.clone(), part.id.clone()))
                        })
                        .collect();
                }
                let mut request = notice(session, session.seq + 1, session.index.cursor());
                request.conditions.last_prompt_tokens = Some(10_000);
                session.notice(client, settings, request).await;
            }
        }
    }
}

struct Clock;

impl Clock {
    fn set(&self, now: u64) {
        crate::clock_note::set_test_now(Some(now));
    }
}

impl Drop for Clock {
    fn drop(&mut self) {
        crate::clock_note::set_test_now(None);
    }
}

fn session_on(kind: Kind, status: bool) -> (Session, Client, Settings, Clock) {
    let clock = Clock;
    clock.set(T0);
    let (mut session, mut client, _, _, mut settings) = fixture();
    settings.clock_note = None;
    settings.keep_min_recovery_percentage = 1.0;
    let entries = kind.entries();
    session.index.extend_counted(entries.clone(), Some("test"));
    *client.entries.lock().unwrap() = entries;
    client.read_token_family = Some("test".into());
    let caps = if status {
        json!(["send_status", "cache_policy"])
    } else {
        json!(["cache_policy"])
    };
    client
        .descriptions
        .lock()
        .unwrap()
        .push_back(Ok(json!({"capabilities": caps})));
    (session, client, settings, clock)
}

#[tokio::test]
async fn reminders_that_need_a_running_turn_are_taken_back_but_a_keep_request_is_not() {
    for (kind, tractable) in [
        (Kind::Ordinary, true),
        (Kind::Ceiling, true),
        (Kind::Keep, false),
    ] {
        let (mut session, client, settings, _clock) = session_on(kind, true);
        *client.descriptions.lock().unwrap() = [Ok(json!({
            "capabilities": ["delivery_order", "send_status"],
            "delivery_order_modes": ["turn_system_cleared", "tool_result", "steer"],
        }))]
        .into();
        client
            .send_replies
            .lock()
            .unwrap()
            .push_back(SendReply::new(states::PENDING).with_submission_id("queued-reminder"));
        kind.pass(&mut session, &client, &settings, true).await;
        assert_eq!(kind.sent(&client).len(), 1, "{kind:?}");
        assert_eq!(
            session.reminder_records.has_ride_sends(),
            tractable,
            "{kind:?}"
        );
        if tractable {
            assert_eq!(
                kind.record(&session)["ride_only"]["submission_id"],
                "queued-reminder"
            );
        }
    }
}

fn status(client: &Client, reply: Result<SendReply, ClientError>) {
    client
        .status_replies
        .lock()
        .unwrap()
        .push_back(StatusReply::reply(reply));
}

fn receipt(kind: &str) -> SendReply {
    SendReply::new("state-is-not-delivery")
        .with_delivered(Delivered::new(kind).with_ref("carrying-row"))
}

async fn first_send(
    kind: Kind,
    session: &mut Session,
    client: &Client,
    settings: &Settings,
) -> String {
    kind.pass(session, client, settings, true).await;
    let all = client.sent.lock().unwrap();
    assert_eq!(all.len(), 1, "first {kind:?} send: {all:?}");
    let id = format!("{}:counter:{FIRST_SEND_NUMBER}", kind.key());
    assert_eq!(all[0].send_id, id);
    id
}

#[tokio::test]
async fn successive_chats_of_one_fonso_send_distinct_reminder_ids() {
    let (sample, _, mut route, mut request, settings) = fixture();
    request.preset = crate::catalog::Preset::Head.as_str().into();
    route.agent_id = Some("same-fonso".into());
    let clock = Clock;
    let mut sent = Vec::new();
    for (chat, now) in [("first-chat", T0), ("second-chat", T0 + 20)] {
        clock.set(now);
        route.session.session = chat.into();
        let client = Client::default();
        let mut session = Session::new(&route, &request, sample.features, None);
        Kind::Keep
            .pass(&mut session, &client, &settings, true)
            .await;
        sent.push(Kind::Keep.sent(&client).remove(0).send_id);
    }
    assert_eq!(
        sent,
        [
            "mc.ctx_keep:counter:1795042320001",
            "mc.ctx_keep:counter:1795042320021"
        ]
    );
}

/// The runner keeps the ids of every send. The state saved here can be an
/// older copy that knows fewer of them, so counting on from it isn't enough.
#[tokio::test]
async fn a_chat_with_older_state_sends_no_id_that_the_runner_knows() {
    for (saved, expected) in [
        (6, T0),
        (T0 - 1, T0),
        // The saved number is ahead when the clock was set back.
        (T0 + 5, T0 + 6),
    ] {
        let (mut session, client, settings, _clock) = session_on(Kind::Keep, true);
        session.restore(crate::store::Durable {
            reminder_counter: saved,
            ..session.durable()
        });
        Kind::Keep
            .pass(&mut session, &client, &settings, true)
            .await;
        assert_eq!(
            Kind::Keep.sent(&client)[0].send_id,
            format!("mc.ctx_keep:counter:{expected}"),
            "saved {saved}"
        );
    }
}

#[tokio::test]
async fn reminder_expiry_on_each_kind() {
    // The recorded request predates expiry. Its ID uses the same fixed
    // starting clock as the test; none of the other captured fields change.
    let base = include_str!("../testdata/reminder-expiry-base-requests.jsonl");
    assert_eq!(base.lines().count(), Kind::ALL.len());
    for (kind, before_expiry) in Kind::ALL.into_iter().zip(base.lines()) {
        let (mut session, client, settings, _clock) = session_on(kind, true);
        first_send(kind, &mut session, &client, &settings).await;
        let request = &kind.sent(&client)[0];
        assert_eq!(
            request.delivery_order().unwrap().unwrap().expires_at_ms,
            Some(DEADLINE),
            "{kind:?} must carry the 30-minute expiry"
        );
        assert_eq!(kind.record(&session)["expires_at_ms"], DEADLINE);
        let expected = before_expiry.replacen(
            r#","template":"#,
            &format!(r#","expires_at_ms":{DEADLINE},"template":"#),
            1,
        );
        assert_eq!(
            serde_json::to_string(request).unwrap(),
            expected,
            "{kind:?}: no other request bytes change"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn reminder_expiry_no_calls_while_quiet_or_on_a_pass_before_expiry() {
    for kind in Kind::ALL {
        let (mut session, client, settings, clock) = session_on(kind, true);
        first_send(kind, &mut session, &client, &settings).await;
        clock.set(DEADLINE - 1);
        status(&client, Ok(SendReply::new(states::EXPIRED)));
        kind.pass(&mut session, &client, &settings, true).await;
        assert!(
            client.status_calls.lock().unwrap().is_empty(),
            "{kind:?}: no lookup before expiry"
        );
        clock.set(DEADLINE + 1);
        tokio::time::advance(Duration::from_secs(31 * 60)).await;
        tokio::task::yield_now().await;
        assert!(
            client.status_calls.lock().unwrap().is_empty(),
            "{kind:?}: no lookup with no pass"
        );
        assert_eq!(client.sent.lock().unwrap().len(), 1);
    }
}

async fn assert_unread(reply: Result<SendReply, ClientError>, name: &str) {
    for kind in Kind::ALL {
        for pressure in [true, false] {
            let (mut session, client, settings, clock) = session_on(kind, true);
            let before = session.nudges.cadence();
            let id = first_send(kind, &mut session, &client, &settings).await;
            let after = session.nudges.cadence();
            status(&client, reply.clone());
            clock.set(DEADLINE + 1);
            kind.pass(&mut session, &client, &settings, pressure).await;
            assert_eq!(
                *client.status_calls.lock().unwrap(),
                [id.as_str()],
                "{name}/{kind:?}: query the original ID once"
            );
            let sends = kind.sent(&client);
            if pressure {
                assert_eq!(
                    sends.len(),
                    2,
                    "{name}/{kind:?}: resend when still due, including the same ordinary band"
                );
                assert_ne!(sends[0].send_id, sends[1].send_id);
                assert_eq!(kind.record(&session)["send_id"], sends[1].send_id);
                assert_eq!(
                    sends[0].delivery_order().unwrap().unwrap().template,
                    sends[1].delivery_order().unwrap().unwrap().template
                );
            } else {
                assert_eq!(
                    sends.len(),
                    1,
                    "{name}/{kind:?}: no reminder when pressure is gone"
                );
                assert!(
                    kind.record(&session).is_null(),
                    "{name}/{kind:?}: clear the old record even when nothing is due"
                );
                match kind {
                    Kind::Ordinary => assert_eq!(session.nudges.cadence(), before),
                    Kind::Ceiling => {
                        assert_ne!(before, after, "the ceiling advanced the ordinary cadence");
                        assert!(!session.nudges.ceiling_sent);
                        assert!(Kind::Ordinary.record(&session).is_null());
                        assert_eq!(
                            session.nudges.cadence(),
                            before,
                            "restore the ordinary cadence the ceiling advanced"
                        );
                    }
                    Kind::Keep => assert!(!session.keep_requested),
                }
            }
        }
    }
}

#[tokio::test]
async fn reminder_expiry_expired_unread() {
    assert_unread(Ok(SendReply::new(states::EXPIRED)), "expired").await;
}

#[tokio::test]
async fn reminder_expiry_superseded() {
    assert_unread(Ok(SendReply::new(states::SUPERSEDED)), "superseded").await;
}

#[tokio::test]
async fn reminder_expiry_retracted_or_never_to_be_known() {
    let answers = [
        ClientError::refused("send_retracted", "withdrawn"),
        crate::replaced_outcome_tests::of_a_status(),
    ];
    for (kind, answer) in Kind::ALL
        .into_iter()
        .flat_map(|kind| answers.iter().map(move |answer| (kind, answer)))
    {
        let (mut session, client, settings, clock) = session_on(kind, true);
        let id = first_send(kind, &mut session, &client, &settings).await;
        clock.set(DEADLINE + 1);
        status(&client, Err(answer.clone()));
        kind.pass(&mut session, &client, &settings, true).await;
        assert_eq!(
            kind.record(&session)["fate"],
            "delivered",
            "{kind:?}: do not send it again after {answer:?}"
        );
        clock.set(DEADLINE + 1_800_001);
        kind.pass(&mut session, &client, &settings, true).await;
        assert_eq!(*client.status_calls.lock().unwrap(), [id]);
        assert_eq!(kind.sent(&client).len(), 1);
    }
}

#[tokio::test]
async fn reminder_expiry_pending_after_deadline() {
    for kind in Kind::ALL {
        for reply in [
            SendReply::new(states::PENDING).with_submission_id("submission-not-send-id"),
            receipt(delivered_as::PENDING),
        ] {
            let (mut session, client, settings, clock) = session_on(kind, true);
            let id = first_send(kind, &mut session, &client, &settings).await;
            clock.set(DEADLINE + 1);
            status(&client, Ok(reply));
            kind.pass(&mut session, &client, &settings, true).await;
            assert_eq!(
                kind.record(&session)["fate"],
                "unknown",
                "{kind:?}: pending is neither final nor proof of non-delivery"
            );
            assert_eq!(kind.sent(&client).len(), 1);
            clock.set(DEADLINE + 1_800_000);
            status(&client, Ok(SendReply::new(states::EXPIRED)));
            kind.pass(&mut session, &client, &settings, true).await;
            assert_eq!(
                client.status_calls.lock().unwrap().as_slice(),
                std::slice::from_ref(&id)
            );
            clock.set(DEADLINE + 1_800_001);
            kind.pass(&mut session, &client, &settings, true).await;
            assert_eq!(*client.status_calls.lock().unwrap(), [id.clone(), id]);
            assert_eq!(kind.sent(&client).len(), 2);
        }
    }
}

#[tokio::test]
async fn reminder_expiry_unknown_send_is_unread() {
    assert_unread(
        Err(ClientError::refused("unknown_send", "no such send")),
        "unknown_send",
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn reminder_expiry_status_misses_are_retried_without_repeating_the_log() {
    for kind in Kind::ALL {
        for reply in [
            StatusReply::reply(Err(ClientError::new("connection lost"))),
            StatusReply::reply(Err(ClientError::refused("not_permitted", "blocked"))),
            StatusReply::reply(Err(ClientError::unanswered("reply may have been lost"))),
            StatusReply::reply(Ok(SendReply::new("future-state"))),
            StatusReply::reply(Ok(receipt("future-receipt"))),
            StatusReply::Hold,
        ] {
            let (mut session, client, settings, clock) = session_on(kind, true);
            let id = first_send(kind, &mut session, &client, &settings).await;
            let cadence = session.nudges.clone();
            let keep_requested = session.keep_requested;
            let (_, logs) = crate::test_log::logged_async(async {
                for attempt in 0..2 {
                    clock.set(DEADLINE + 1 + attempt as u64 * 1_800_000);
                    client
                        .status_replies
                        .lock()
                        .unwrap()
                        .push_back(reply.clone());
                    kind.pass(&mut session, &client, &settings, true).await;
                    assert_eq!(
                        *client.status_calls.lock().unwrap(),
                        vec![id.clone(); attempt + 1]
                    );
                    let record = kind.record(&session);
                    assert_eq!(
                        record["send_id"], id,
                        "{kind:?}: keep the record when the lookup fails"
                    );
                    assert_eq!(record["expires_at_ms"], DEADLINE);
                    assert_eq!(record["fate"], "unknown");
                    assert_eq!(session.nudges, cadence);
                    assert_eq!(session.keep_requested, keep_requested);
                    assert_eq!(kind.sent(&client).len(), 1);
                }
            })
            .await;
            assert_eq!(
                logs.matches("reminder delivery status is unknown").count(),
                1,
                "{kind:?}: {logs}"
            );
            clock.set(DEADLINE + 3_600_001);
            status(&client, Ok(SendReply::new(states::EXPIRED)));
            kind.pass(&mut session, &client, &settings, true).await;
            assert_eq!(kind.sent(&client).len(), 2);
        }
    }
}

#[tokio::test]
async fn reminder_expiry_unsupported_runner_keeps_acceptance_without_lookup() {
    for kind in Kind::ALL {
        let (mut session, client, settings, clock) = session_on(kind, false);
        first_send(kind, &mut session, &client, &settings).await;
        let record = kind.record(&session);
        assert_eq!(
            kind.sent(&client)[0]
                .delivery_order()
                .unwrap()
                .unwrap()
                .expires_at_ms,
            Some(DEADLINE)
        );
        clock.set(DEADLINE + 1);
        let (_, logs) = crate::test_log::logged_async(async {
            for _ in 0..2 {
                kind.pass(&mut session, &client, &settings, true).await;
                assert_eq!(kind.record(&session), record);
                assert!(client.status_calls.lock().unwrap().is_empty());
                assert_eq!(kind.sent(&client).len(), 1);
            }
        })
        .await;
        assert_eq!(
            logs.matches("runner does not declare send_status").count(),
            1,
            "{kind:?}: {logs}"
        );
    }
}

#[tokio::test]
async fn reminder_expiry_restart_and_live_rows_both_ways() {
    use crate::store::{live_reader, Store};
    for kind in Kind::ALL {
        let dir = scratch_dir("reminder-row-compatibility");
        let path = dir.path().join("sessions.db");
        let (mut original, client, settings, clock) = session_on(kind, true);
        let id = first_send(kind, &mut original, &client, &settings).await;
        original.no_progress = Some(("task".to_owned(), false));
        let store = Store::open(&path).unwrap();
        let state = original.durable();
        store.save(&original.key, &state).unwrap();
        drop(store);
        let database = rusqlite::Connection::open(&path).unwrap();
        let new_row: String = database
            .query_row("SELECT state FROM sessions", [], |row| row.get(0))
            .unwrap();
        let live_state: live_reader::Durable =
            serde_json::from_str(&new_row).expect("the live reader accepts a new row");
        let old_row = serde_json::to_string(&live_state).unwrap();
        let mut new_value: Value = serde_json::from_str(&new_row).unwrap();
        new_value
            .as_object_mut()
            .unwrap()
            .remove("reminder_records")
            .expect("new row has a record");
        assert_eq!(
            serde_json::from_str::<Value>(&old_row).unwrap(),
            new_value,
            "the live reader keeps all the old fields"
        );

        let (mut restarted, _, route, mut setup, _) = fixture();
        setup.newest = original.index.cursor();
        restarted.restore(Store::open(&path).unwrap().load(&original.key).unwrap());
        restarted
            .setup(&client, &settings, &route, &setup, original.features)
            .await;
        assert_eq!(kind.record(&restarted), kind.record(&original));
        clock.set(DEADLINE + 1);
        status(&client, Ok(SendReply::new(states::EXPIRED)));
        kind.pass(&mut restarted, &client, &settings, true).await;
        assert_eq!(*client.status_calls.lock().unwrap(), [id]);
        assert_eq!(
            kind.sent(&client).len(),
            2,
            "{kind:?}: resend even after a restart"
        );

        database
            .execute("UPDATE sessions SET state = ?1", [&old_row])
            .unwrap();
        let live_row = Store::open(&path)
            .unwrap()
            .load(&original.key)
            .expect("the new reader accepts a live row");
        let (mut old, _, _, _, _) = fixture();
        old.restore(live_row);
        old.setup(&client, &settings, &route, &setup, original.features)
            .await;
        assert!(old.reminder_records.is_empty());
        assert_eq!(old.nudges, state.nudges);
        assert_eq!(old.keep_requested, state.keep_requested);
        kind.pass(&mut old, &client, &settings, true).await;
        assert_eq!(
            client.status_calls.lock().unwrap().len(),
            1,
            "{kind:?}: no lookup on a live-build row"
        );
        assert_eq!(
            kind.sent(&client).len(),
            2,
            "{kind:?}: preserve live cadence on the live-build row"
        );
        assert!(old.reminder_records.is_empty());
    }
}

#[tokio::test]
async fn reminder_expiry_fallback_records_the_accepted_id_only() {
    let kind = Kind::Ceiling;
    let (mut session, client, settings, clock) = session_on(kind, true);
    client
        .send_refusals
        .lock()
        .unwrap()
        .push_back(reminder_delivery_tests::template_refusal());
    kind.pass(&mut session, &client, &settings, true).await;
    let sends = kind.sent(&client);
    assert_eq!(sends.len(), 2);
    assert_ne!(sends[0].send_id, sends[1].send_id);
    for request in &sends {
        assert_eq!(
            request.delivery_order().unwrap().unwrap().expires_at_ms,
            Some(DEADLINE)
        );
    }
    assert_eq!(kind.record(&session)["send_id"], sends[1].send_id);
    clock.set(DEADLINE + 1);
    status(&client, Ok(receipt(delivered_as::STEP)));
    kind.pass(&mut session, &client, &settings, true).await;
    assert_eq!(
        *client.status_calls.lock().unwrap(),
        [sends[1].send_id.as_str()]
    );
}

#[tokio::test]
async fn a_terminal_send_refusal_does_not_repeat_the_keep_reminder() {
    let kind = Kind::Keep;
    let (mut session, client, settings, clock) = session_on(kind, true);
    let refusal =
        include_bytes!("../testdata/broca-replaced-outcome-v1-preview/session.send.error.json");
    client
        .send_refusals
        .lock()
        .unwrap()
        .push_back(crate::transport::send_refusal_from_wire_for_test(refusal));

    kind.pass(&mut session, &client, &settings, true).await;
    assert!(
        session.keep_requested,
        "the reminder may already have arrived"
    );
    assert_eq!(kind.record(&session)["fate"], "delivered");

    clock.set(DEADLINE + 1);
    kind.pass(&mut session, &client, &settings, true).await;
    assert_eq!(kind.sent(&client).len(), 1);
    assert!(client.status_calls.lock().unwrap().is_empty());
}

/// Nothing is left to take back when the turn ends: the runner has said that
/// it can't tell any more what became of the reminder.
#[tokio::test]
async fn a_terminal_send_refusal_leaves_no_reminder_to_take_back() {
    for kind in [Kind::Ordinary, Kind::Ceiling] {
        let (mut session, client, settings, _clock) = session_on(kind, true);
        *client.descriptions.lock().unwrap() = [Ok(json!({
            "capabilities": ["delivery_order", "send_status"],
            "delivery_order_modes": ["turn_system_cleared", "tool_result", "steer"],
        }))]
        .into();
        let refusal =
            include_bytes!("../testdata/broca-replaced-outcome-v1-preview/session.send.error.json");
        client
            .send_refusals
            .lock()
            .unwrap()
            .push_back(crate::transport::send_refusal_from_wire_for_test(refusal));
        kind.pass(&mut session, &client, &settings, true).await;
        assert_eq!(kind.sent(&client).len(), 1, "{kind:?}");
        assert_eq!(kind.record(&session)["fate"], "delivered", "{kind:?}");
        assert!(!session.reminder_records.has_ride_sends(), "{kind:?}");
    }
}

#[tokio::test]
async fn reminder_expiry_keep_hundred_waits_for_a_new_stay() {
    let kind = Kind::Keep;
    let (mut session, client, mut settings, clock) = session_on(kind, true);
    settings.keep_min_recovery_percentage = 100.0;
    first_send(kind, &mut session, &client, &settings).await;
    clock.set(T0 + 1);
    kind.pass(&mut session, &client, &settings, true).await;
    assert_eq!(kind.sent(&client).len(), 1);
    session.conditions.last_prompt_tokens = Some(10_000);
    session.end_pressure_stay_below(&settings, Standing::Current);
    kind.pass(&mut session, &client, &settings, true).await;
    let sends = kind.sent(&client);
    assert_eq!(sends.len(), 2);
    assert_eq!(kind.record(&session)["send_id"], sends[1].send_id);
    assert_eq!(kind.record(&session)["expires_at_ms"], DEADLINE + 1);
    assert!(client.status_calls.lock().unwrap().is_empty());
}

/// A harness that takes messages only between turns refuses a reminder. It
/// isn't tried again on every pass; a new Setup allows another try.
#[tokio::test]
async fn a_reminder_the_harness_cannot_take_is_tried_once_per_setup() {
    for kind in Kind::ALL {
        let (mut session, client, settings, _clock) = session_on(kind, true);
        let refusal = || ClientError::refused(errors::DELIVERY_UNSUPPORTED, "no mode");
        client.send_refusals.lock().unwrap().push_back(refusal());
        let (_, logs) = crate::test_log::logged_async(async {
            for _ in 0..3 {
                kind.pass(&mut session, &client, &settings, true).await;
            }
        })
        .await;
        assert_eq!(kind.sent(&client).len(), 1, "{kind:?}");
        assert!(kind.record(&session).is_null(), "{kind:?}");
        assert!(!logs.contains("session.send failed"), "{logs}");

        let (_, _, route, setup, _) = fixture();
        let features = session.features;
        session
            .setup(&client, &settings, &route, &setup, features)
            .await;
        assert!(session.undeliverable_reminders.is_empty(), "{kind:?}");
    }
}

#[tokio::test]
async fn reminder_expiry_notice_retries_keep_on_the_same_pass() {
    let kind = Kind::Keep;
    let (mut session, client, settings, clock) = session_on(kind, true);
    let mut first = notice(&session, 1, session.index.cursor());
    first.conditions.last_prompt_tokens = Some(70_000);
    first.conditions.last_prompt_view = Some(0);
    session.notice(&client, &settings, first).await;
    let id = kind.sent(&client)[0].send_id.clone();
    assert!(session.keep_requested);

    clock.set(DEADLINE + 1);
    status(&client, Ok(SendReply::new(states::EXPIRED)));
    let mut request = notice(&session, 2, session.index.cursor());
    request.conditions.last_prompt_tokens = Some(70_000);
    request.conditions.last_prompt_view = Some(0);
    session.notice(&client, &settings, request).await;

    assert_eq!(*client.status_calls.lock().unwrap(), [id]);
    assert_eq!(
        kind.sent(&client).len(),
        2,
        "resolve expiry before checking the keep latch on the notice"
    );
    assert!(session.keep_requested);
}

#[tokio::test(start_paused = true)]
async fn reminder_expiry_all_status_calls_share_one_budget() {
    let mut records = serde_json::Map::new();
    for kind in Kind::ALL {
        let (mut session, client, settings, _clock) = session_on(kind, true);
        first_send(kind, &mut session, &client, &settings).await;
        let state = serde_json::to_value(&session.reminder_records).unwrap();
        records.extend(
            state
                .as_object()
                .unwrap()
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
    }
    let (mut session, client, _, clock) = session_on(Kind::Ordinary, true);
    session.reminder_records = serde_json::from_value(Value::Object(records)).unwrap();
    client.status_replies.lock().unwrap().extend([
        StatusReply::Hold,
        StatusReply::Hold,
        StatusReply::Hold,
    ]);
    clock.set(DEADLINE + 1);
    let started = tokio::time::Instant::now();
    session.resolve_expired_reminders(&client).await;
    assert_eq!(
        started.elapsed(),
        Duration::from_millis(500),
        "all lookups share the same 500 ms"
    );
    let calls = client.status_calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    for kind in Kind::ALL {
        assert!(calls.contains(&format!("{}:counter:{FIRST_SEND_NUMBER}", kind.key())));
        assert_eq!(kind.record(&session)["fate"], "unknown");
    }
}

#[tokio::test(start_paused = true)]
async fn reminder_expiry_view_is_published_before_a_held_lookup_and_the_next_ride_gets_a_view() {
    use crate::{module::Module, store::Store};
    use cortexkit_role_compaction::ride::RideAnswer;

    let dir = scratch_dir("reminder-status-view-budget");
    let store = Store::open(&dir.path().join("sessions.db")).unwrap();
    let (mut original, client, settings, clock) = session_on(Kind::Ordinary, true);
    let id = first_send(Kind::Ordinary, &mut original, &client, &settings).await;
    // Use real stored tool outputs: only their measured sizes were needed to
    // get the first reminder, but the notice and ride must both edit a result.
    let mut entries = Kind::Ordinary.entries();
    for (n, entry) in entries.iter_mut().enumerate().skip(1) {
        let tokens = entry.parts[0].tokens.take();
        *entry = Entry::new(
            entry.ordinal,
            entry.mid.clone(),
            Role::Assistant,
            entry.ordinal,
            vec![output_part(&format!("result-{n}"), entry.ordinal)],
        );
        entry.parts[0].tokens = tokens;
    }
    original.index = Index::default();
    original.index.extend_counted(entries.clone(), Some("test"));
    *client.entries.lock().unwrap() = entries;
    original.queued.insert(("m2".into(), "result-1".into()));
    store.save(&original.key, &original.durable()).unwrap();
    let (_, _, route, mut setup, _) = fixture();
    setup.newest = original.index.cursor();
    client
        .descriptions
        .lock()
        .unwrap()
        .push_back(Ok(json!({"capabilities": ["send_status", "cache_policy"]})));
    client
        .status_replies
        .lock()
        .unwrap()
        .push_back(StatusReply::Hold);
    let module = Module::new(client, settings, None, Some(store));
    let client = module.runner_client();
    module.setup(route, setup).unwrap();
    module.idle_foreground(&original.key).await.unwrap();
    let offered_before = client.offered.lock().unwrap().len();

    let mut request = notice(&original, 1, original.index.cursor());
    request.conditions.last_prompt_tokens = Some(70_000);
    request.conditions.last_prompt_view = Some(0);
    let mut ride = RideRequest::new(
        vec![RideCause::OverLimit],
        1_500,
        request.conditions.clone(),
    )
    .with_request_tokens(105_000);
    clock.set(DEADLINE + 1);
    let started = tokio::time::Instant::now();
    module.notice(&original.key, request).unwrap();
    tokio::time::timeout(Duration::from_millis(100), client.status_started.notified())
        .await
        .expect("the expired reminder is checked on this pass");
    assert_eq!(
        started.elapsed(),
        Duration::ZERO,
        "the mock is still holding the status reply"
    );
    assert_eq!(*client.status_calls.lock().unwrap(), [id]);
    {
        let offered = client.offered.lock().unwrap();
        assert_eq!(
            offered.len(),
            offered_before + 1,
            "publish this pass's view before asking for status"
        );
        ride.applied_view = Some(offered.last().unwrap().applied());
    }
    let answer = module.ride(&original.key, ride).await.unwrap();
    assert!(
        matches!(answer, RideAnswer::View { .. }),
        "the queued 1,500 ms ride must still get a view: {answer:?}"
    );
    assert_eq!(
        started.elapsed(),
        Duration::from_millis(500),
        "the held status lookup uses only its bounded share of the ride deadline"
    );
}

#[tokio::test]
async fn reminder_expiry_final_receipt_never_repeats_or_is_looked_up_again() {
    for kind in Kind::ALL {
        for how in [
            delivered_as::STEP,
            delivered_as::TURN,
            delivered_as::UNKNOWN,
        ] {
            let (mut session, client, settings, clock) = session_on(kind, true);
            let id = first_send(kind, &mut session, &client, &settings).await;
            clock.set(DEADLINE + 1);
            status(&client, Ok(receipt(how)));
            kind.pass(&mut session, &client, &settings, true).await;
            assert_eq!(
                client.status_calls.lock().unwrap().as_slice(),
                std::slice::from_ref(&id),
                "{kind:?}/{how}: look up the accepted send ID once"
            );
            assert_eq!(
                kind.record(&session)["fate"],
                "delivered",
                "{kind:?}/{how}: final receipt must not repeat"
            );
            // Even a runner offering `expired` here must not be asked again.
            status(&client, Ok(SendReply::new(states::EXPIRED)));
            clock.set(DEADLINE + 2);
            kind.pass(&mut session, &client, &settings, true).await;
            assert_eq!(
                *client.status_calls.lock().unwrap(),
                [id],
                "{kind:?}/{how}: do not check a final record again"
            );
            assert_eq!(
                kind.sent(&client).len(),
                1,
                "{kind:?}/{how}: keep the old cadence"
            );
        }
    }
}

#[tokio::test]
async fn reminder_expiry_immediate_receipt_never_checked() {
    for kind in Kind::ALL {
        for how in [
            delivered_as::STEP,
            delivered_as::TURN,
            delivered_as::UNKNOWN,
        ] {
            let (mut session, client, settings, clock) = session_on(kind, true);
            client.send_replies.lock().unwrap().push_back(receipt(how));
            first_send(kind, &mut session, &client, &settings).await;
            assert_eq!(kind.record(&session)["fate"], "delivered", "{kind:?}/{how}");
            clock.set(DEADLINE + 1);
            kind.pass(&mut session, &client, &settings, true).await;
            assert!(client.status_calls.lock().unwrap().is_empty());
            assert_eq!(kind.sent(&client).len(), 1);
        }
    }
}
