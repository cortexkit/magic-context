//! A session set up in a new module process follows the first turn an
//! earlier process sent for it, as its one summary run.

use super::*;
use crate::memory_profile::desk_tests;
use crate::summary::run::account_wait_send_tests::{Answer, Client};
use crate::summary::two_pass::turn_one;
use std::sync::Arc;

pub(super) fn session(dir: &std::path::Path) -> (Session, Settings) {
    let (mut session, settings) = super::super::lifecycle_tests::head_fixture(dir);
    session.set_memory_context(desk_tests::context());
    session.summaries = Default::default();
    session
        .db
        .as_ref()
        .unwrap()
        .with_connection(|conn| conn.execute("DELETE FROM compartments", []))
        .unwrap();
    (session, settings)
}

/// Keep a first turn over messages 1 to 4 whose run the runner named, as an
/// earlier module process leaves it.
fn keep_dispatched(session: &Session) {
    keep_dispatched_as(session, false, None);
}

/// [`keep_dispatched`], for a run that was (`wrapup`) a "Summarize history"
/// attempt and that spent `floor_lift` to start.
pub(in crate::session) fn keep_dispatched_as(
    session: &Session,
    wrapup: bool,
    floor_lift: Option<turn_one::FloorLift>,
) {
    turn_one::fixture::keep_dispatched(
        session.db.as_ref().unwrap(),
        &session.writable_memory_level().unwrap(),
        &session.key,
        session.memory_context.as_ref(),
        (1, 4),
        wrapup,
        floor_lift,
    );
}

fn visits(session: &Session) -> Option<i64> {
    turn_one::fixture::visits(session.db.as_ref().unwrap())
}

fn keep_payer_gate(session: &Session, gate: crate::summary::payer::Gate) {
    let db = session.db.as_ref().unwrap();
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_stage_attempts SET state = ?1,
           request_json = json_set(request_json, '$.payerGate', json(?2)) WHERE stage = 'turn_one'",
            rusqlite::params![
                if gate == crate::summary::payer::Gate::Resting {
                    "dispatched"
                } else {
                    "superseded"
                },
                serde_json::to_string(&gate).unwrap(),
            ],
        )
    })
    .unwrap();
    crate::summary::follow::read_at_start(db);
}

#[test]
fn payer_ended_hold_blocks_emergency_until_next_setup() {
    use crate::summary::payer::Gate;
    let dir = tempfile::tempdir().unwrap();
    let (mut chat, settings) = session(dir.path());
    keep_dispatched(&chat);
    keep_payer_gate(&chat, Gate::Setup);
    assert!(chat.account_wait_admits_at(100.0, NOW).is_none());
    assert_eq!(
        chat.summarizer_wait(),
        Some((crate::summary::account_wait::Party::Capacity, i64::MAX))
    );
    assert!(chat
        .restart_follow(&settings, &crate::stop_session::Sessions::default())
        .is_none());
    assert!(chat.account_wait_admits_at(100.0, NOW).is_some());
}

#[test]
fn payer_lost_send_admits_only_history_with_a_newer_message() {
    use cortexkit_role_compaction::read::{Entry, Role};
    let dir = tempfile::tempdir().unwrap();
    let (mut chat, settings) = session(dir.path());
    let newest = chat.index.entries().last().unwrap().ordinal;
    keep_dispatched(&chat);
    keep_payer_gate(
        &chat,
        crate::summary::payer::Gate::Lost {
            newest,
            by_person: false,
        },
    );
    assert!(chat
        .restart_follow(&settings, &crate::stop_session::Sessions::default())
        .is_none());
    assert!(chat.account_wait_admits_at(100.0, NOW).is_none());
    chat.index
        .extend([Entry::new(newest + 1, "new-work", Role::User, 0, vec![])]);
    assert!(chat.account_wait_admits_at(100.0, NOW).is_some());
    assert_eq!(
        chat.summarized_through(),
        None,
        "no summary skipped the lost chunk"
    );
}

fn append_new_work(chat: &mut Session) {
    use cortexkit_role_compaction::part::{Part, PartBody};
    use cortexkit_role_compaction::read::{Entry, Role};
    let newest = chat.index.entries().last().unwrap().ordinal;
    let mut part = Part::new(
        "p",
        PartBody::Text {
            text: "Check the new result.".into(),
        },
    );
    part.tag = Some(newest + 1);
    chat.index.extend([Entry::new(
        newest + 1,
        "new-work",
        Role::User,
        newest + 1,
        vec![part],
    )]);
}

#[tokio::test]
async fn replacing_a_suffix_opens_a_lost_gate_but_only_after_a_new_message() {
    use crate::summary::follow::tests::{End, Runner};
    let dir = tempfile::tempdir().unwrap();
    let (mut chat, settings) = session(dir.path());
    let lost_at = chat.index.entries().last().unwrap().ordinal;
    keep_dispatched(&chat);
    keep_payer_gate(
        &chat,
        crate::summary::payer::Gate::Lost {
            newest: lost_at,
            by_person: false,
        },
    );
    assert!(chat.account_wait_admits_at(100.0, NOW).is_none());
    // The branch point still leaves the paid chunk in messages 1 to 4.
    assert!(lost_at >= 6);
    let from_ordinal = lost_at - 1;
    let held = chat
        .index
        .entries()
        .iter()
        .filter(|entry| entry.ordinal < from_ordinal);
    let mut undo = NoticeRequest::new(chat.seq + 1, chat.conditions.clone());
    undo.entries = held.cloned().collect();
    let last = undo.entries.last().unwrap();
    undo.newest = Some(Cursor::new(
        last.ordinal,
        last.mid.clone(),
        last.digest.clone(),
    ));
    undo.events.push(Event::TranscriptChanged { from_ordinal });
    let runner = Runner::new(End::Completed);
    runner.set_entries(&undo.entries);
    assert!(chat.notice(&runner, &settings, undo).await.is_none());
    assert_eq!(
        chat.index.entries().last().unwrap().ordinal,
        from_ordinal - 1
    );
    assert!(chat.account_wait_admits_at(100.0, NOW).is_none());
    append_new_work(&mut chat);
    assert_eq!(chat.index.entries().last().unwrap().mid, "new-work");
    assert!(chat.index.entries().last().unwrap().ordinal < lost_at);
    assert!(
        chat.account_wait_admits_at(100.0, NOW).is_some(),
        "new history was held only because the transcript rewound from {lost_at}"
    );
}

#[test]
fn a_finished_wrapup_does_not_authorize_an_automatic_resend() {
    let dir = tempfile::tempdir().unwrap();
    let (mut chat, _) = session(dir.path());
    keep_dispatched_as(&chat, true, None);
    keep_payer_gate(
        &chat,
        crate::summary::payer::Gate::Lost {
            newest: chat.index.entries().last().unwrap().ordinal,
            by_person: true,
        },
    );
    assert!(
        chat.wrapup_target.is_none(),
        "the person has no pending wrap-up"
    );
    assert!(
        chat.account_wait_admits_at(100.0, NOW).is_none(),
        "an old lost wrap-up admitted an automatic summary without new work"
    );
}

fn ready_for_an_automatic_summary(
    chat: &mut Session,
    runner: &crate::summary::follow::tests::Runner,
) {
    use cortexkit_role_compaction::part::{Part, PartBody};
    use cortexkit_role_compaction::read::{Entry, Role};
    let newest = chat.index.entries().last().unwrap().ordinal;
    // Keep a substantial older prompt to summarize after setting aside the latest reply.
    chat.index.extend(
        [Role::User, Role::Assistant]
            .into_iter()
            .enumerate()
            .map(|(i, role)| {
                let ordinal = newest + 1 + i as u64;
                let mut part = Part::new(
                    "p",
                    PartBody::Text {
                        text: "The result of the inspection follows. "
                            .repeat(4_000)
                            .into(),
                    },
                );
                part.tag = Some(ordinal);
                Entry::new(ordinal, format!("m{ordinal}"), role, ordinal, vec![part])
            }),
    );
    runner.set_entries(chat.index.entries());
}

async fn next_notice_sends(
    chat: &mut Session,
    settings: &Settings,
    runner: &crate::summary::follow::tests::Runner,
) {
    runner.set_entries(chat.index.entries());
    let next = chat
        .summary_due_after(settings, true)
        .expect("the notice can start a summary");
    assert!(next.follow.is_none());
    let sends = runner.sends();
    let result = run::run(runner, chat.db.as_deref(), &next).await;
    assert_eq!(
        runner.sends(),
        sends + 1,
        "one new summary send: {result:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_send_refused_outcome_unknown_waits_for_a_new_message_on_notices() {
    use crate::summary::follow::tests::{End, Runner};
    let dir = tempfile::tempdir().unwrap();
    let (mut chat, settings) = session(dir.path());
    let runner = Runner::new(End::Completed);
    ready_for_an_automatic_summary(&mut chat, &runner);
    *runner.send_transport.lock().unwrap() = Some(Arc::new(|_, _| {
        Box::pin(async { Err(crate::replaced_outcome_tests::of_a_send()) })
    }));
    let request = chat
        .summary_due_after(&settings, true)
        .expect("the original notice can start a summary");
    assert!(chat.drain.spent > 0);
    let result = run::run(&runner, chat.db.as_deref(), &request).await;
    assert!(
        matches!(result, Err(run::SummaryError::OutcomeUnknown(_))),
        "{result:?}"
    );
    chat.summary_finished(&runner, &settings, result, NOW).await;
    assert_eq!(
        chat.drain.spent, 0,
        "an automatic loss releases its reservation"
    );
    assert_eq!(
        chat.app.failures, 0,
        "a lost answer is not an automatic failure"
    );
    *runner.send_transport.lock().unwrap() = None;
    assert!(chat.summary_due_after(&settings, true).is_none());
    assert_eq!(runner.sends(), 0);
    crate::summary::follow::read_at_start(chat.db.as_deref().unwrap());
    assert!(
        chat.summary_due_after(&settings, true).is_none(),
        "the gate survives a process restart"
    );
    append_new_work(&mut chat);
    next_notice_sends(&mut chat, &settings, &runner).await;
}

#[tokio::test(start_paused = true)]
async fn restart_waits_for_new_history_after_an_unknown_chat_or_run_or_unreadable_result() {
    use crate::summary::follow::tests::{send_and_stop, End, Runner};
    for (status_refusal, result_refusal) in [
        (Some("unknown_session"), None),
        (Some("unknown_run"), None),
        (None, Some("unavailable")),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (mut chat, settings) = session(dir.path());
        let runner = Runner::new(End::Completed);
        ready_for_an_automatic_summary(&mut chat, &runner);
        let db = chat.db.clone().unwrap();
        let request = chat.summary_request(&settings, 1, 5, false, false);
        send_and_stop(&runner, &db, &request).await;
        *runner.status_refusal.lock().unwrap() = status_refusal;
        *runner.status_state.lock().unwrap() = result_refusal.map(|_| "completed");
        *runner.result_refusal.lock().unwrap() = result_refusal;
        let follow = chat
            .restart_follow(&settings, &Default::default())
            .expect("follow the named run");
        let result = run::run(&runner, Some(&db), &follow).await;
        assert!(matches!(result, Ok(None)), "{status_refusal:?} {result:?}");
        chat.summary_finished(&runner, &settings, result, NOW).await;
        assert!(
            chat.summary_due_after(&settings, true).is_none(),
            "{status_refusal:?}"
        );
        assert_eq!(runner.sends(), 1);
        *runner.status_refusal.lock().unwrap() = None;
        *runner.result_refusal.lock().unwrap() = None;
        append_new_work(&mut chat);
        next_notice_sends(&mut chat, &settings, &runner).await;
    }
}

#[tokio::test(start_paused = true)]
async fn restart_never_follows_a_sending_record_and_waits_for_a_new_message() {
    use crate::summary::follow::tests::{End, Runner};
    let dir = tempfile::tempdir().unwrap();
    let (mut chat, settings) = session(dir.path());
    let runner = Runner::new(End::Completed);
    ready_for_an_automatic_summary(&mut chat, &runner);
    let at_send = Arc::new(tokio::sync::Notify::new());
    *runner.send_transport.lock().unwrap() = Some(Arc::new({
        let at_send = Arc::clone(&at_send);
        move |_, _| {
            let at_send = Arc::clone(&at_send);
            Box::pin(async move {
                at_send.notify_one();
                std::future::pending().await
            })
        }
    }));
    let db = chat.db.clone().unwrap();
    let request = chat.summary_request(&settings, 1, 5, false, false);
    tokio::select! {
        () = at_send.notified() => {},
        result = run::run(&runner, Some(&db), &request) => panic!("the send has not answered: {result:?}"),
    }
    *runner.send_transport.lock().unwrap() = None;
    assert_eq!(crate::summary::follow::tests::states_of(&db), ["sending"]);
    crate::summary::follow::read_at_start(&db);
    assert!(chat
        .restart_follow(&settings, &Default::default())
        .is_none());
    assert!(
        chat.summary_due_after(&settings, true).is_none(),
        "the existing tail is newer than the chunk, not the send"
    );
    append_new_work(&mut chat);
    next_notice_sends(&mut chat, &settings, &runner).await;
}

#[tokio::test(start_paused = true)]
async fn restart_retries_a_known_failed_run_without_a_new_message() {
    use crate::summary::follow::tests::{send_and_stop, End, Runner};
    let dir = tempfile::tempdir().unwrap();
    let (mut chat, settings) = session(dir.path());
    let runner = Runner::new(End::Failed);
    ready_for_an_automatic_summary(&mut chat, &runner);
    let db = chat.db.clone().unwrap();
    let request = chat.summary_request(&settings, 1, 5, false, false);
    send_and_stop(&runner, &db, &request).await;
    let follow = chat.restart_follow(&settings, &Default::default()).unwrap();
    let result = run::run(&runner, Some(&db), &follow).await;
    assert!(matches!(result, Ok(None)), "{result:?}");
    chat.summary_finished(&runner, &settings, result, NOW).await;
    assert!(chat.payer_gate().is_none());
    assert_eq!(runner.sends(), 1, "the follow did not send");
    next_notice_sends(&mut chat, &settings, &Runner::new(End::Completed)).await;
}

#[tokio::test(start_paused = true)]
async fn a_wrapup_uses_its_next_counted_try_after_a_lost_answer() {
    use crate::summary::follow::tests::{End, Runner};
    crate::summary::account_wait::TEST_NOW_MS
        .scope(NOW, async {
            let dir = tempfile::tempdir().unwrap();
            let (mut chat, settings) = session(dir.path());
            with_wrapup(&mut chat);
            let runner = Runner::new(End::Completed);
            *runner.send_transport.lock().unwrap() = Some(Arc::new(|_, _| {
                Box::pin(async { Err(crate::replaced_outcome_tests::of_a_send()) })
            }));
            let start = chat.wrapup_retry_deadline().unwrap();
            let request = chat
                .fire_wrapup_retry(&settings, start, start.at_ms)
                .unwrap();
            assert_eq!(request.trigger, Some("wrapup"));
            let spent = chat.drain.spent;
            assert!(spent > 0);
            let result = run::run(&runner, chat.db.as_deref(), &request).await;
            assert!(
                matches!(result, Err(run::SummaryError::OutcomeUnknown(_))),
                "{result:?}"
            );
            chat.summary_finished(&runner, &settings, result, start.at_ms)
                .await;
            assert_eq!(
                chat.drain.spent, spent,
                "a wrap-up loss keeps its reservation spent"
            );
            assert_eq!(chat.app.failures, 1, "a wrap-up loss counts as a failure");
            let retry = serde_json::to_value(chat.wrapup_retry.as_ref().unwrap()).unwrap();
            assert_eq!(retry["tries"], 1, "the first charged try was not refunded");
            let next = chat
                .wrapup_retry_deadline()
                .expect("lost outcome does not pause the wrap-up");
            assert_eq!(next.at_ms, start.at_ms + 5 * 60_000);
            *runner.send_transport.lock().unwrap() = None;
            let request = chat.fire_wrapup_retry(&settings, next, next.at_ms).unwrap();
            let _ = run::run(&runner, chat.db.as_deref(), &request).await;
            assert_eq!(runner.sends(), 1, "no new message was required");
        })
        .await;
}

#[test]
fn a_saved_wrapup_target_does_not_authorize_an_automatic_summary_behind_a_lost_gate() {
    use crate::summary::payer::Gate;
    let dir = tempfile::tempdir().unwrap();
    let (mut chat, _) = session(dir.path());
    keep_dispatched(&chat);
    with_wrapup(&mut chat);
    keep_payer_gate(
        &chat,
        Gate::Lost {
            newest: chat.index.entries().last().unwrap().ordinal,
            by_person: false,
        },
    );
    assert!(chat.wrapup_may_pass_lost_gate());
    assert!(chat.account_wait_admits_at(100.0, NOW).is_none());
    assert!(chat.account_wait_admits_for(100.0, NOW, true).is_some());
}

#[tokio::test]
async fn the_wrapup_timer_continues_behind_a_lost_gate_but_pauses_for_a_resting_run() {
    use crate::summary::payer::Gate;
    crate::summary::account_wait::TEST_NOW_MS
        .scope(NOW, async {
            for resting in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let (mut chat, _) = session(dir.path());
                keep_dispatched(&chat);
                with_wrapup(&mut chat);
                let deadline = chat.wrapup_retry_deadline().expect("the timer was armed");
                let gate = if resting {
                    Gate::Resting
                } else {
                    Gate::Lost {
                        newest: chat.index.entries().last().unwrap().ordinal,
                        by_person: false,
                    }
                };
                keep_payer_gate(&chat, gate);
                chat.restore_wrapup_retry_schedule(NOW);
                assert_eq!(chat.wrapup_retry_deadline(), (!resting).then_some(deadline));
            }
        })
        .await;
}

#[tokio::test]
async fn a_persons_wrapup_can_pass_a_saved_lost_gate_without_clearing_it() {
    use crate::summary::payer::Gate;
    let dir = tempfile::tempdir().unwrap();
    let (mut chat, settings) = session(dir.path());
    keep_dispatched(&chat);
    keep_payer_gate(
        &chat,
        Gate::Lost {
            newest: chat.index.entries().last().unwrap().ordinal,
            by_person: false,
        },
    );
    assert!(chat.summary_due_after(&settings, true).is_none());
    with_wrapup(&mut chat);
    assert!(chat
        .payer_person_follow(&settings, &Arc::default())
        .await
        .is_none());
    assert!(matches!(chat.payer_gate(), Some(Gate::Lost { .. })));
    assert!(chat.account_wait_admits_at(100.0, NOW).is_none());
    assert!(chat.account_wait_admits_for(100.0, NOW, true).is_some());

    // An ordinary restart reloads the gate and restores the pending wrap-up's target.
    crate::summary::follow::read_at_start(chat.db.as_deref().unwrap());
    assert!(chat.payer_gate().is_some());
    assert!(chat.pending_wrapup_summary(&settings).is_some());
}

#[tokio::test]
async fn payer_switch_wrapup_reads_then_closes_a_resting_run_without_waiting_for_new_history() {
    use crate::summary::account_wait::TEST_NOW_MS;
    use crate::summary::follow::tests::{End, Runner};
    use crate::summary::payer::{self, Gate};
    TEST_NOW_MS
        .scope(NOW, async {
            let dir = tempfile::tempdir().unwrap();
            let (mut chat, settings) = session(dir.path());
            keep_dispatched(&chat);
            let newest = chat.index.entries().last().unwrap().ordinal;
            chat.db.as_ref().unwrap().with_connection(|conn| conn.execute(
                "UPDATE memory_stage_attempts SET request_json = json_set(request_json, '$.newestAtSend', json(?1))",
                [newest.to_string()],
            )).unwrap();
            keep_payer_gate(&chat, Gate::Resting);
            with_wrapup(&mut chat);
            assert!(chat.wrapup_retry_deadline().is_none());
            assert!(chat.wrapup_summary_due(&settings).is_none());
            chat.wrapup_target.as_mut().unwrap().switch = true;

            let runner = Runner::new(End::Completed);
            *runner.payer_scope_refusal.lock().unwrap() = Some(payer::ENDED);
            *runner.payer_unscoped_refusal.lock().unwrap() = Some("scope_owner_mismatch");
            let wake = chat
                .payer_person_follow(
                    &settings,
                    &Arc::new(crate::stop_session::Sessions::default()),
                )
                .await
                .unwrap();
            let result = run::run(&runner, chat.db.as_deref(), &wake).await;
            assert_eq!(runner.unscoped_queries.lock().unwrap().len(), 1);
            assert!(matches!(
                result,
                Err(run::SummaryError::Payer(payer::Exit::Unreachable {
                    by_person: true,
                    ..
                }))
            ));
            chat.summary_finished(&runner, &settings, result, NOW).await;
            assert_eq!(runner.sends(), 0, "waking the resting summary is read-only");
            assert!(matches!(chat.payer_gate(), Some(Gate::Lost { .. })));
            assert!(chat.account_wait_admits_at(100.0, NOW).is_none());
            crate::summary::follow::read_at_start(chat.db.as_deref().unwrap());
            assert!(matches!(
                chat.payer_gate(),
                Some(Gate::Lost {
                    by_person: true,
                    ..
                })
            ));
            let replacement = chat.wrapup_summary_due(&settings).unwrap();
            assert!(
                replacement.follow.is_none(),
                "the accepted switch can start a new side chat"
            );
        })
        .await;
}

#[test]
fn a_digestless_noncompiled_run_is_left_for_review_instead_of_followed() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    keep_dispatched(&session);
    session.db.as_ref().unwrap().with_connection(|conn| conn.execute(
        "UPDATE memory_stage_attempts SET request_json=json_remove(request_json, '$.memoryPackDigest')", [],
    )).unwrap();
    assert!(session
        .restart_follow(&settings, &crate::stop_session::Sessions::default())
        .is_none());
    assert_eq!(
        visits(&session),
        None,
        "no attempt was spent under unverifiable prompts"
    );
}

#[tokio::test]
async fn a_session_set_up_after_a_restart_follows_its_first_turn_as_its_summary_run() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    keep_dispatched(&session);
    let request = session
        .restart_follow(&settings, &crate::stop_session::Sessions::default())
        .expect("the record is followed");
    assert!(request.follow.is_some());
    assert_eq!((request.from, request.until), (1, 5));
    assert!(
        session.summarizing,
        "no ordinary run starts beside the follow"
    );
    assert_eq!(visits(&session), Some(1));
    assert!(session
        .restart_follow(&settings, &crate::stop_session::Sessions::default())
        .is_none());
}

/// After a start the text of the chat's own pack can come late. Until then
/// nobody can tell whose run it is, and it stays on the list.
#[test]
fn a_run_is_still_followed_once_the_chats_pack_has_come() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    keep_dispatched(&session);
    let own = session.memory_context.clone().unwrap();
    let stops = crate::stop_session::Sessions::default();
    // Without its pack's text a chat works with the built-in one.
    use crate::memory_context::ContextAnswer::NotAnswering;
    session.set_memory_context(crate::memory_profile::resolve(
        &NotAnswering,
        &NotAnswering,
        &[],
    ));
    assert!(session.restart_follow(&settings, &stops).is_none());
    session.set_memory_context(own);
    assert!(session.restart_follow(&settings, &stops).is_some());
}

/// The runner can prove after the restart that no model worked on the run.
/// Its try isn't lost then, not even the last one.
#[tokio::test(start_paused = true)]
async fn a_followed_run_that_never_ran_gives_its_try_back() {
    let (sent, followed) = end_sent_and_followed(Started::ByTimer, || {
        Err(run::SummaryError::NeverRan(wait_until(NOW + 60_000)))
    })
    .await;
    assert_eq!(tries(&sent), 0, "{sent}");
    assert_eq!(tries(&followed), 0, "{followed}");
    // A run that no timer started took no try.
    let (sent, followed) = end_sent_and_followed(Started::Ordinary, || {
        Err(run::SummaryError::NeverRan(wait_until(NOW + 60_000)))
    })
    .await;
    assert_eq!(tries(&sent), tries(&followed), "{followed}");
}

/// A start makes a saved wrap-up's next run only when no timer decides it.
/// Used tries, a time that is set and a run that was cut off stay the timer's.
#[tokio::test(start_paused = true)]
async fn a_start_leaves_counted_tries_to_the_timer() {
    crate::summary::account_wait::TEST_NOW_MS
        .scope(NOW, async {
            for (retry, runs) in [
                (serde_json::json!({"tries": 0}), true),
                (serde_json::json!({"tries": 2}), true),
                (serde_json::json!({"tries": 6}), false),
                (serde_json::json!({"tries": 1, "under_way": true}), false),
                (
                    serde_json::json!({"tries": 1, "next": {"at_ms": NOW + 1, "cause": "failure"}}),
                    false,
                ),
                (serde_json::json!({"tries": 0, "expires_ms": NOW}), false),
            ] {
                let dir = tempfile::tempdir().unwrap();
                let (mut chat, settings) = session(dir.path());
                with_wrapup(&mut chat);
                let mut saved = serde_json::json!({
                    "next": null, "stopped": false, "expires_ms": NOW + 3_600_000,
                });
                saved
                    .as_object_mut()
                    .unwrap()
                    .extend(retry.as_object().unwrap().clone());
                chat.wrapup_retry = serde_json::from_value(saved).unwrap();
                let request = chat.resumed_wrapup_summary(&settings, NOW);
                assert_eq!(request.is_some(), runs, "{retry}");
            }
        })
        .await;
}

#[tokio::test]
async fn a_session_already_summarizing_starts_no_follow() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    keep_dispatched(&session);
    session.summarizing = true;
    assert!(session
        .restart_follow(&settings, &crate::stop_session::Sessions::default())
        .is_none());
    assert_eq!(visits(&session), None, "the record is not touched");
}

#[tokio::test]
async fn a_follow_with_nothing_to_publish_leaves_the_next_pass_free_to_send() {
    let client = Client::new(Answer::RefuseSend);
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    keep_dispatched(&session);
    let _request = session
        .restart_follow(&settings, &crate::stop_session::Sessions::default())
        .unwrap();
    session
        .summary_finished(&client, &settings, Ok(None), 1)
        .await;
    assert!(!session.summarizing);
    assert!(session.no_progress.is_none());
    // An ordinary run that found nothing does hold the next one back.
    let _request = session.begin_summary(&settings, 1, 5, false, false);
    session
        .summary_finished(&client, &settings, Ok(None), 1)
        .await;
    assert!(session.no_progress.is_some());
}

#[tokio::test]
async fn a_chat_set_up_twice_in_one_process_looks_its_record_up_once() {
    let client = Client::new(Answer::RefuseSend);
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    keep_dispatched(&session);
    let first = session
        .restart_follow(&settings, &crate::stop_session::Sessions::default())
        .expect("followed at the first Setup");
    // The follow gave its run up: the record is superseded, and nothing is
    // left for this process to look up.
    session
        .summary_finished(&client, &settings, Ok(None), 1)
        .await;
    drop(first);
    assert!(
        session
            .restart_follow(&settings, &crate::stop_session::Sessions::default())
            .is_none(),
        "the second Setup follows nothing"
    );
    assert_eq!(visits(&session), Some(1), "and reads no record again");
}

#[tokio::test]
async fn a_wrapup_saved_before_a_restart_waits_for_the_followed_run() {
    let client = Client::new(Answer::RefuseSend);
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    let last = session.index.entries().last().unwrap();
    let target = crate::session::wrapup::Target {
        until: last.ordinal + 1,
        last_mid: last.mid.clone(),
        switch: false,
        host: false,
    };
    // Restored from the store at Setup, as a new process restores it.
    session.wrapup_target = Some(target.clone());
    keep_dispatched(&session);
    let _request = session
        .restart_follow(&settings, &crate::stop_session::Sessions::default())
        .expect("the record is followed");
    assert!(
        session.wrapup_summary_due(&settings).is_none(),
        "no wrap-up run starts beside the followed one"
    );
    session
        .summary_finished(&client, &settings, Ok(None), 1)
        .await;
    assert_eq!(
        session.wrapup_target,
        Some(target),
        "the wrap-up still waits for its summary"
    );
}

/// What the end of a run leaves for the wrap-up: its retry state and the
/// summarizer status the apps read.
fn wrapup_state(session: &mut Session, now: i64) -> serde_json::Value {
    serde_json::json!({
        "retry": serde_json::to_value(session.wrapup_retry.as_ref()).unwrap(),
        "attempt": session.wrapup_attempt,
        "status": session.summarizer_projection().row(now),
    })
}

/// A wait for an account the run met.
fn wait_until(until_ms: i64) -> crate::summary::account_wait::AccountWait {
    crate::summary::account_wait::AccountWait {
        at_ms: crate::summary::account_wait::now_ms(),
        until_ms,
        code: "account_limit_exhausted".into(),
        send: crate::summary::account_wait::SendKind::TurnOne,
        refusal: None,
        cause: crate::summary::account_wait::Cause::AccountLimit,
        person_ending: None,
        no_model: None,
        spend_limit: None,
    }
}

const NOW: i64 = 100_000;

/// A "Summarize history" of the whole transcript, saved with its retry
/// timer armed, as a session holds it once the command was accepted.
fn with_wrapup(session: &mut Session) {
    let last = session.index.entries().last().unwrap();
    session.wrapup_target = Some(crate::session::wrapup::Target {
        until: last.ordinal + 1,
        last_mid: last.mid.clone(),
        switch: false,
        host: false,
    });
    session.wrapup_retry = Some(crate::session::wrapup_retry::Retry::new(NOW));
    session.wrapup_timer_ready = true;
    session.restore_wrapup_retry_schedule(NOW);
}

/// How the wrap-up's run is started in [`end_sent_and_followed`].
#[derive(Clone, Copy, Debug)]
enum Started {
    /// The wrap-up's retry timer fired and charged a try.
    ByTimer,
    /// An ordinary pass, no wrap-up attempt.
    Ordinary,
}

/// Start the run as `started` says, in `session`: the request the run is sent
/// with.
fn start(session: &mut Session, settings: &Settings, started: Started) -> run::Request {
    match started {
        Started::ByTimer => {
            let deadline = session.wrapup_retry_deadline().expect("an armed timer");
            session
                .fire_wrapup_retry(settings, deadline, deadline.at_ms)
                .expect("the timer starts a run")
        }
        Started::Ordinary => session.begin_summary(settings, 1, 5, false, false),
    }
}

/// End one run with `result`, once in the process that sent it and once in
/// a later process that follows it after a restart, and return what each
/// leaves for the wrap-up. The later process restores the chat's saved
/// state and finds the send record the earlier one kept, with the flags the
/// run was sent with.
async fn end_sent_and_followed(
    started: Started,
    result: fn() -> Result<Option<run::Summarized>, run::SummaryError>,
) -> (serde_json::Value, serde_json::Value) {
    let client = Client::new(Answer::RefuseSend);
    crate::summary::account_wait::TEST_NOW_MS
        .scope(NOW, async {
            // The process that sent the run sees it end.
            let sent_dir = tempfile::tempdir().unwrap();
            let (mut sent, settings) = session(sent_dir.path());
            with_wrapup(&mut sent);
            let _request = start(&mut sent, &settings, started);
            sent.summary_finished(&client, &settings, result(), NOW)
                .await;
            let by_sender = wrapup_state(&mut sent, NOW);
            // The same run, sent by a process that stopped before its end.
            let old_dir = tempfile::tempdir().unwrap();
            let (mut old, _) = session(old_dir.path());
            with_wrapup(&mut old);
            let request = start(&mut old, &settings, started);
            // A new process restores the chat and follows the run.
            let new_dir = tempfile::tempdir().unwrap();
            let (mut new, _) = session(new_dir.path());
            new.restore(old.durable());
            // Setup reads the index and arms the wrap-up's timer.
            new.index_ready = old.index_ready;
            new.wrapup_timer_ready = true;
            keep_dispatched_as(&new, request.trigger == Some("wrapup"), None);
            let _follow = new
                .restart_follow(&settings, &crate::stop_session::Sessions::default())
                .expect("the run is followed");
            new.summary_finished(&client, &settings, result(), NOW)
                .await;
            (by_sender, wrapup_state(&mut new, NOW))
        })
        .await
}

fn tries(state: &serde_json::Value) -> &serde_json::Value {
    &state["retry"]["tries"]
}

/// A followed \"Summarize history\" run that is stopped leaves the saved mark
/// that keeps the wrap-up's timer off, and the paused state, as the stop of
/// the sent run does.
#[tokio::test(start_paused = true)]
async fn a_followed_wrapup_run_that_is_stopped_leaves_the_saved_mark() {
    let (sent, followed) = end_sent_and_followed(Started::ByTimer, || {
        Err(run::SummaryError::SessionStopped(Box::new(
            run::SummaryError::Failed("stopped".into()),
        )))
    })
    .await;
    assert_eq!(followed["retry"]["stopped"], true, "{followed}");
    assert_eq!(followed["status"]["summarizer"]["state"], "paused");
    assert_eq!(sent, followed);
}

/// A followed ordinary run sets no mark on a stop and touches no wrap-up
/// counter.
#[tokio::test(start_paused = true)]
async fn a_followed_ordinary_run_that_is_stopped_sets_no_wrapup_mark() {
    let (sent, followed) = end_sent_and_followed(Started::Ordinary, || {
        Err(run::SummaryError::SessionStopped(Box::new(
            run::SummaryError::Failed("stopped".into()),
        )))
    })
    .await;
    assert_eq!(followed["retry"]["stopped"], false, "{followed}");
    assert_eq!(tries(&followed), 0, "{followed}");
    assert_eq!(sent, followed);
}

/// A followed run that gives its run up leaves the chat's saved state as
/// the restart left it, byte for byte: the wrap-up's retry state, the
/// failure marks, the drain and the account wait. The wrap-up's timer is
/// then armed as after a restart without a follow, and the ordinary planner
/// starts one run.
#[tokio::test(start_paused = true)]
async fn a_followed_run_given_up_leaves_the_chat_as_the_restart_left_it() {
    let client = Client::new(Answer::RefuseSend);
    crate::summary::account_wait::TEST_NOW_MS
        .scope(NOW, async {
            for wrapup in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let (mut session, settings) = session(dir.path());
                if wrapup {
                    with_wrapup(&mut session);
                }
                // What the earlier process saved, and a wait this process met.
                session.app.failures = 2;
                session.app.failures_since_success = 1;
                session.drain.spent = 600;
                session.account_wait = Some(crate::summary::account_wait::Waiting::new(
                    wait_until(NOW + 60_000),
                    None,
                ));
                keep_dispatched_as(&session, wrapup, None);
                let saved = serde_json::to_value(session.durable()).unwrap();
                let waiting = session.account_wait.clone();
                let _follow = session
                    .restart_follow(&settings, &crate::stop_session::Sessions::default())
                    .unwrap();
                assert!(
                    session.wrapup_retry_deadline().is_none(),
                    "a run is in flight"
                );
                session
                    .summary_finished(&client, &settings, Ok(None), NOW)
                    .await;
                assert_eq!(
                    serde_json::to_value(session.durable()).unwrap(),
                    saved,
                    "wrapup {wrapup}"
                );
                assert_eq!(session.account_wait, waiting, "wrapup {wrapup}");
                assert!(session.no_progress.is_none());
                assert!(!session.wrapup_attempt);
                if wrapup {
                    // The session worker restores the schedule after each
                    // job, as after the Setup of a restart without a follow.
                    session.account_wait = None;
                    session.restore_wrapup_retry_schedule(NOW);
                    assert!(
                        session.wrapup_retry_deadline().is_some(),
                        "the wrap-up's timer is armed again"
                    );
                    let next = session
                        .summary_due(&settings)
                        .expect("the ordinary path starts a run");
                    assert_eq!(next.from, 1);
                    assert!(next.follow.is_none(), "a sent run");
                    assert!(session.summary_due(&settings).is_none(), "one run");
                }
            }
        })
        .await;
}

/// The drain's spend is saved when a run starts and is not given back when
/// a later process gives the run up: that share of the summary budget stays
/// spent, a kept limit.
#[tokio::test(start_paused = true)]
async fn a_followed_run_given_up_leaves_the_drain_spent() {
    let client = Client::new(Answer::RefuseSend);
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    session.drain.spent = 600;
    keep_dispatched(&session);
    let _follow = session
        .restart_follow(&settings, &crate::stop_session::Sessions::default())
        .unwrap();
    session
        .summary_finished(&client, &settings, Ok(None), NOW)
        .await;
    assert_eq!(session.drain.spent, 600);
}

/// A followed "Summarize history" run that publishes counts as that
/// wrap-up's run; a followed ordinary run that publishes does not.
#[tokio::test(start_paused = true)]
async fn a_followed_wrapup_run_that_publishes_counts_as_the_wrapups_run() {
    crate::summary::account_wait::TEST_NOW_MS
        .scope(NOW, async {
            for wrapup in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                let (mut session, settings) = session(dir.path());
                with_wrapup(&mut session);
                let total = session.index.entries().len() as u64;
                session.summarizer_status.get_or_insert_default().wrapup =
                    Some(crate::app_read::summarizer::Wrapup::new(NOW, 1, total));
                keep_dispatched_as(&session, wrapup, None);
                let _follow = session
                    .restart_follow(&settings, &crate::stop_session::Sessions::default())
                    .expect("followed");
                let client =
                    Client::new(Answer::RefuseSend).with_entries(session.index.entries().to_vec());
                let result = published(&session, 1, 5);
                session
                    .summary_finished(&client, &settings, Ok(Some(result)), NOW)
                    .await;
                assert_eq!(session.summarized_through(), Some(4), "published");
                let runs_done = session
                    .summarizer_status
                    .as_ref()
                    .and_then(|status| status.wrapup.as_ref())
                    .map(|wrapup| wrapup.runs_done);
                assert_eq!(runs_done, Some(u64::from(wrapup)), "wrapup {wrapup}");
            }
        })
        .await;
}

/// The answer a follow validated over messages `from..until`, for the send
/// record the session's follow names.
fn published(session: &Session, from: u64, until: u64) -> run::Summarized {
    let compartment = serde_json::from_value(serde_json::json!({
        "sequence": session.summaries.len(), "start_message": from, "end_message": until - 1,
        "start_message_id": format!("m{from}"), "end_message_id": format!("m{}", until - 1),
        "title": "Earlier work", "content": "A summary of the earlier work.", "p1": "Earlier work."
    }))
    .unwrap();
    let send = session
        .db
        .as_ref()
        .unwrap()
        .with_connection(|conn| -> rusqlite::Result<turn_one::Send> {
            let stage: String = conn.query_row(
                "SELECT stage_key FROM memory_stage_attempts WHERE stage = 'turn_one'",
                [],
                |row| row.get(0),
            )?;
            Ok(turn_one::inherited(conn, &stage)?.expect("open").send)
        })
        .unwrap();
    run::Summarized {
        telemetry: None,
        validated: crate::summary::validate::ValidatedChunk {
            compartments: vec![compartment],
            ..Default::default()
        },
        source: run::PublicationSource::new(from, until, session.index.entries()),
        publication: Some(turn_one::Publication {
            send,
            project: session.writable_memory_level().unwrap(),
            session: session.key.session.clone(),
            blocks: Vec::new(),
            candidates: Vec::new(),
        }),
        continuation: None,
    }
}

/// A followed run that publishes keeps the lift its earlier process spent.
#[tokio::test(start_paused = true)]
async fn a_followed_run_that_publishes_keeps_its_floor_lift_spent() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    session.floor_lifted_for = Some("m1".into());
    keep_dispatched_as(
        &session,
        false,
        Some(turn_one::FloorLift {
            mark: Some((1, "m1".into())),
            lifted_before: Some("previous-prompt".into()),
        }),
    );
    let _follow = session
        .restart_follow(&settings, &crate::stop_session::Sessions::default())
        .expect("followed");
    let client = Client::new(Answer::RefuseSend).with_entries(session.index.entries().to_vec());
    let result = published(&session, 1, 5);
    session
        .summary_finished(&client, &settings, Ok(Some(result)), NOW)
        .await;
    assert_eq!(session.summarized_through(), Some(4), "published");
    assert!(session.floor_pending_for.is_none());
    assert_eq!(session.floor_lifted_for.as_deref(), Some("m1"));
}

/// The send record says the run was a wrap-up attempt, but the chat's saved
/// state holds no wrap-up: the run ends as an ordinary run.
#[tokio::test]
async fn a_followed_wrapup_run_without_a_saved_wrapup_ends_as_an_ordinary_run() {
    let client = Client::new(Answer::RefuseSend);
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    keep_dispatched_as(&session, true, None);
    let log = crate::test_log::capture();
    let _follow = session
        .restart_follow(&settings, &crate::stop_session::Sessions::default())
        .expect("followed");
    // A stop ends the followed run as a run of this chat.
    session
        .summary_finished(
            &client,
            &settings,
            Err(run::SummaryError::SessionStopped(Box::new(
                run::SummaryError::Failed("stopped".into()),
            ))),
            NOW,
        )
        .await;
    assert!(!session.wrapup_attempt);
    assert!(log
        .text()
        .contains("a followed wrap-up run has no wrap-up saved to count for"));
}

/// The status the apps read while a run is followed is a running summarizer,
/// as for a sent run in flight. A chat read cold before its Setup shows no
/// run: the follow starts at Setup, and the cold read knows nothing of the
/// run the earlier process sent.
#[tokio::test]
async fn a_followed_run_reads_as_running_and_a_cold_chat_before_setup_shows_no_run() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    keep_dispatched(&session);
    let path = dir.path().join("sessions-cold.db");
    let store = crate::store::Store::open(&path).unwrap();
    store.save(&session.key, &session.durable()).unwrap();
    let cold = crate::app_read::AppRead::new(Some(path), None)
        .read(
            "session_data.read",
            serde_json::json!({"session": session.key, "section": "summarizer"}),
        )
        .await
        .unwrap();
    assert_ne!(cold["row"]["summarizer"]["state"], "running", "{cold}");
    let _follow = session
        .restart_follow(&settings, &crate::stop_session::Sessions::default())
        .unwrap();
    assert_eq!(
        session.summarizer_projection().row(NOW)["summarizer"]["state"],
        "running"
    );
}

/// Three fixed sequences of six charged timer runs that each use the model
/// and then meet a wait, with a restart during the first, third or sixth.
/// The run in flight is followed and gives its run up (the follow only takes
/// a finished answer); the try its timer firing charged before the restart
/// stays charged, and the wrap-up allows six charged runs in all, not one
/// more. (No generated-sequence test of the six-run bound is available to
/// insert restarts into.)
#[tokio::test(start_paused = true)]
async fn six_charged_timer_runs_with_a_restart_among_them_allow_no_seventh() {
    let client = Client::new(Answer::RefuseSend);
    for restart_at in [1, 3, 6] {
        crate::summary::account_wait::TEST_NOW_MS
            .scope(NOW, async {
                let dir = tempfile::tempdir().unwrap();
                let (mut chat, settings) = session(dir.path());
                with_wrapup(&mut chat);
                let paid = |at: i64| {
                    Err(run::SummaryError::PaidThenWait {
                        error: "paid".into(),
                        wait: wait_until(at + 30_000),
                    })
                };
                // The first run, before any timer.
                let _ = chat.begin_summary(&settings, 1, 5, false, false);
                chat.wrapup_attempt = true;
                chat.summary_finished(&client, &settings, paid(NOW), NOW)
                    .await;
                for run in 1..=6 {
                    let deadline = chat
                        .wrapup_retry_deadline()
                        .unwrap_or_else(|| panic!("run {run} after a restart at {restart_at}"));
                    let request = chat
                        .fire_wrapup_retry(&settings, deadline, deadline.at_ms)
                        .unwrap_or_else(|| {
                            panic!("run {run} (restart at {restart_at}) did not start")
                        });
                    if run == restart_at {
                        // A restart: the chat keeps what it saved (its
                        // wrap-up and retry state), and the new process
                        // knows nothing of the run in flight until it finds
                        // the send record at Setup.
                        chat.summarizing = false;
                        chat.wrapup_attempt = false;
                        chat.reservation = None;
                        chat.run_start = None;
                        keep_dispatched_as(&chat, request.trigger == Some("wrapup"), None);
                        let _follow = chat
                            .restart_follow(&settings, &crate::stop_session::Sessions::default())
                            .expect("followed");
                        chat.summary_finished(&client, &settings, Ok(None), deadline.at_ms)
                            .await;
                        // As the session worker does after each job.
                        chat.restore_wrapup_retry_schedule(deadline.at_ms);
                    } else {
                        chat.summary_finished(
                            &client,
                            &settings,
                            paid(deadline.at_ms),
                            deadline.at_ms,
                        )
                        .await;
                    }
                }
                assert!(
                    chat.wrapup_retry_deadline().is_none(),
                    "a seventh charged run is not allowed (restart at {restart_at})"
                );
                assert!(chat.wrapup_target.is_some());
            })
            .await;
    }
}

/// Nothing says that a run failed which a restart cut off, so it is made
/// again at once. But in case the summary itself ends the program, the third
/// time in a row waits like a failure.
#[tokio::test(start_paused = true)]
async fn a_try_that_a_restart_cut_off_is_made_again_at_once_but_not_for_ever() {
    let client = Client::new(Answer::RefuseSend);
    crate::summary::account_wait::TEST_NOW_MS
        .scope(NOW, async {
            let dir = tempfile::tempdir().unwrap();
            let (mut chat, settings) = session(dir.path());
            with_wrapup(&mut chat);
            let failed = || Err(run::SummaryError::Failed("no answer".into()));
            let _ = chat.begin_summary(&settings, 1, 5, false, false);
            chat.wrapup_attempt = true;
            chat.summary_finished(&client, &settings, failed(), NOW)
                .await;
            let first = chat.wrapup_retry_deadline().unwrap();
            // Start the run that is due, restart, and say when the next is.
            let cut_off = |chat: &mut Session, due: crate::session::wrapup_retry::Deadline| {
                let now = due.at_ms;
                assert!(chat.fire_wrapup_retry(&settings, due, now).is_some());
                // What the store keeps is all that the next process has.
                chat.wrapup_retry =
                    serde_json::from_value(serde_json::to_value(&chat.wrapup_retry).unwrap())
                        .unwrap();
                chat.summarizing = false;
                chat.wrapup_attempt = false;
                chat.reservation = None;
                chat.run_start = None;
                chat.restore_wrapup_retry_schedule(now);
                chat.wrapup_retry_deadline().unwrap()
            };
            let second = cut_off(&mut chat, first);
            assert_eq!(second.at_ms, first.at_ms);
            let third = cut_off(&mut chat, second);
            assert_eq!(third.at_ms, first.at_ms);
            // Each was a try, for the model may have worked on it.
            let fourth = cut_off(&mut chat, third);
            assert_eq!(fourth.at_ms - first.at_ms, 30 * 60_000);
            let now = fourth.at_ms;
            assert!(chat.fire_wrapup_retry(&settings, fourth, now).is_some());
            chat.summary_finished(&client, &settings, failed(), now)
                .await;
            let fifth = chat.wrapup_retry_deadline().unwrap();
            assert_eq!(fifth.at_ms - now, 60 * 60_000);
            // That one ended by itself, so the next one is the first again.
            let sixth = cut_off(&mut chat, fifth);
            assert_eq!(sixth.at_ms, fifth.at_ms);
        })
        .await;
}

/// The count of tries holds for runs that a restart cut off, too, and only a
/// restart cuts a run off.
#[tokio::test(start_paused = true)]
async fn neither_the_last_try_nor_a_run_of_this_process_is_made_again_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let (mut chat, settings) = session(dir.path());
    with_wrapup(&mut chat);
    let kept = |tries: u8| {
        serde_json::from_value(serde_json::json!({
            "tries": tries, "next": null, "stopped": false,
            "expires_ms": NOW + 3_600_000, "under_way": true,
        }))
        .unwrap()
    };
    for (tries, again) in [(5, Some(NOW)), (6, None)] {
        chat.wrapup_retry = Some(kept(tries));
        chat.restore_wrapup_retry_schedule(NOW);
        let next = chat.wrapup_retry_deadline().map(|next| next.at_ms);
        assert_eq!(next, again, "after {tries} tries");
    }

    chat.wrapup_retry = Some(kept(0));
    chat.restore_wrapup_retry_schedule(NOW);
    let due = chat.wrapup_retry_deadline().unwrap();
    assert!(chat.fire_wrapup_retry(&settings, due, NOW).is_some());
    chat.summarizing = false;
    chat.restore_wrapup_retry_schedule(NOW);
    assert!(chat.wrapup_retry_deadline().unwrap().at_ms > NOW);
}

/// The names of every field of the chat's in-memory state ([`Session`]) that
/// differs between `before` and `after`. The pattern names every field
/// without `..`, so a field added to [`Session`] does not compile here until
/// it is listed, and from then on it is compared like the others. Shared
/// handles (the stores, the move gate) are compared by identity; every other
/// field by its whole value, except three that have no `Debug` and are not
/// summary state: the view builder's validation cache, the history head's
/// newer-summary cache, and the apps' incremental read model. All three are
/// rebuilt from the transcript and the views, and no summary run's end
/// writes them.
fn changed_fields(before: &Session, after: &Session) -> Vec<&'static str> {
    fn handle<T: ?Sized>(handle: &Option<std::sync::Arc<T>>) -> Option<*const T> {
        handle.as_ref().map(std::sync::Arc::as_ptr)
    }
    let mut changed = Vec::new();
    macro_rules! compare {
        (
            by_value: [$($value:ident),* $(,)?],
            by_handle: [$($handle:ident),* $(,)?],
            not_compared: [$($skipped:ident),* $(,)?] $(,)?
        ) => {{
            let Session { $($value,)* $($handle,)* $($skipped: _,)* } = before;
            $(
                if format!("{:?}", $value) != format!("{:?}", after.$value) {
                    changed.push(stringify!($value));
                }
            )*
            $(
                if handle($handle) != handle(&after.$handle) {
                    changed.push(stringify!($handle));
                }
            )*
        }};
    }
    compare!(
        by_value: [
            build_move_hold, command_answers, wrapup_target, wrapup_history, host_compaction, prepared_view, management, wrapup_retry, wrapup_timer_ready,
            summarizer_status, wrapup_attempt, wrapup_ask_spend_limit, app,
            app_decisions, app_decisions_revision, app_decisions_unsaved, app_cause, key,
            features, preset, reminder_counter, reminder_records, reminder_status_log,
            undeliverable_reminders, render_failed, conditions, limits,
            window_over_budget, child_harness, view_anchor, warned_no_prompt, logged_memory_budget_bound, threshold,
            surface_tokens, notes, index, search_dirty_from,
            search_reconcile_from, named_search_changes, scan_counts, due_window, legacy_summary_scan, index_ready, retry_named_notice,
            transcript_behind, suspended, suspended_reason, latest, first_view_tries, setup_view_seen, empty_head,
            version, newest_applied, reading_stale,
            ignored_reading, prompt_views_untrusted, late_readings, spent_reading, queued, reclaim_bookmark,
            notice_keep, swept_this_stay, next_pressure_pass, keep_due, kept_parts,
            emergency_latched, next_latch, next_rearm,
            summary_unshown, latest_unknown, adoption_retry, summaries_missing, next_keep,
            failed_parts, keep_requested, pending_keep, pending_keep_after, handled_keep_call,
            seq, summaries, summaries_unread, damaged_summaries_from, reverted_summaries, revert_delete_failed, baseline, summarizing, open_refusal,
            refusal_unjudged, refusal_summary_due,
            following_restart, saved_turn_two_asked, stretch_check_pending, pending_publication, summary_input_deleted, account_wait,
            routing_not_ready_streak, app_rounds_without_result, run_start, last_served_ms, fold_due, project, workdir,
            agent_id, setup_scope, chat_scope, chat_unscoped, scope_was_saved, next_baseline, next_flush, caveman, next_caveman, next_covered,
            refused_once, transcript_retry, head_stale, marker_possible, lost_view_due,
            lost_view_offers, lost_view_offer, nudges, reduce_reminder_plan, clock_note, cut,
            pruned_turns, tools_only, no_progress, floor_lifted_for, floor_pending_for, floor_lift_short, drain,
             reservation, image_outputs, media_texts, memory_context, memory_context_agent, fleet_placement, last_memory_context_read, memory_context_saved_only, app_memory_packs, setup_pack_state,
            workspace_write_pending, project_context_write_pending, last_project_read,
            authority, memory_categories, head_classes, unconfirmed,
            mural_image, move_floor, move_floor_unplaced_logged, move_floor_held,
            numbers_refused, numbers_floor_held, numbers_covered, numbers_views_held,
            numbers_running_logged, numbers_unknown_tags, reoffer_pending, signed_floor,
            disproved_floor, statement_seq, statement_epoch, statement_late, late_statements,
            runner_reads, agent_recorded, read_wait, witness, owed, refused_reads,
        ],
        by_handle: [live_move_gate, personal_background, db, store],
        not_compared: [
            view_validation, head_summaries, app_projection, live_pack_authority,
        ],
    );
    changed
}

/// The fields a give-up changes by design: the floor lift the followed run
/// spent (the earlier process let the run read past the protected tail's
/// floor once) is given back, so the next ordinary pass can ask the same
/// question. Two other differences from a restart without a follow are not
/// in-memory state that changes, and are not compared here: the share of the
/// summary budget (the drain) the run used stays spent, as it was saved,
/// and the run's telemetry row is marked recovered in the store.
const GIVE_UP_CHANGES: [&str; 2] = ["floor_lifted_for", "floor_pending_for"];

/// A followed run given up changes nothing in the chat's in-memory state but
/// the floor lift it gives back, whatever ended it, with and without a
/// wrap-up, and whatever the chat held when the follow began: an account
/// wait, the wrap-up's armed retry, a routing-readiness streak, failure
/// marks.
#[tokio::test(start_paused = true)]
async fn a_give_up_changes_nothing_in_the_chats_state_whatever_ended_it() {
    let client = Client::new(Answer::RefuseSend);
    for wrapup in [false, true] {
        // Each end followed on a store of its own: what it hands the session.
        let ends = crate::summary::follow::tests::given_up_results().await;
        assert_eq!(ends.len(), 11);
        for (end, result) in ends {
            assert!(matches!(result, Ok(None)), "{end}: {result:?}");
            let dir = tempfile::tempdir().unwrap();
            let (mut session, settings) = session(dir.path());
            if wrapup {
                with_wrapup(&mut session);
            }
            session.app.failures = 2;
            session.drain.spent = 600;
            session.routing_not_ready_streak = 3;
            session.app_rounds_without_result = 2;
            session.account_wait = Some(crate::summary::account_wait::Waiting::new(
                wait_until(run::now_ms() + 60_000),
                None,
            ));
            session.floor_lifted_for = Some("m1".into());
            keep_dispatched_as(
                &session,
                wrapup,
                Some(turn_one::FloorLift {
                    mark: Some((1, "m1".into())),
                    lifted_before: Some("previous-prompt".into()),
                }),
            );
            let before = session.clone();
            let _follow = session
                .restart_follow(&settings, &crate::stop_session::Sessions::default())
                .expect("followed");
            session
                .summary_finished(&client, &settings, result, NOW)
                .await;
            assert_eq!(
                changed_fields(&before, &session),
                GIVE_UP_CHANGES,
                "{end}, wrapup {wrapup}"
            );
            assert_eq!(session.floor_pending_for, Some((1, "m1".into())));
            assert_eq!(session.floor_lifted_for.as_deref(), Some("previous-prompt"));
        }
    }
}

/// A routing-readiness streak the chat built up before the follow stays as
/// it was when the follow gives its run up, as it would without a follow.
#[tokio::test(start_paused = true)]
async fn cut_down_give_up_restores_the_routing_readiness_streak() {
    let client = Client::new(Answer::RefuseSend);
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    session.routing_not_ready_streak = 3;
    keep_dispatched(&session);
    let _follow = session
        .restart_follow(&settings, &crate::stop_session::Sessions::default())
        .expect("followed");
    session
        .summary_finished(&client, &settings, Ok(None), NOW)
        .await;
    assert_eq!(
        session.routing_not_ready_streak, 3,
        "the follow's give-up changed retry state that a restart without it leaves alone"
    );
}

/// While a followed run is in flight the apps read a running summarizer with
/// no wait, and the wrap-up's timer is not armed, whatever the chat waited
/// for before: a person, an account, the wrap-up's own retry time. A
/// give-up then shows the chat exactly as before, with its wait and its
/// deadline.
#[tokio::test(start_paused = true)]
async fn a_followed_run_in_flight_shows_no_wait_and_arms_no_timer() {
    let client = Client::new(Answer::RefuseSend);
    crate::summary::account_wait::TEST_NOW_MS
        .scope(NOW, async {
            for (account, person, deadline) in [
                (false, true, false),
                (false, false, true),
                (false, true, true),
                (true, false, true),
            ] {
                let case = format!("account {account}, person {person}, deadline {deadline}");
                let dir = tempfile::tempdir().unwrap();
                let (mut session, settings) = session(dir.path());
                with_wrapup(&mut session);
                if !deadline {
                    session.wrapup_retry.as_mut().unwrap().stop();
                }
                if account || person {
                    let mut wait = wait_until(NOW + 60_000);
                    if person {
                        wait.cause = crate::summary::account_wait::Cause::SignIn;
                        wait.person_ending = Some("sign in again".into());
                    }
                    session.account_wait =
                        Some(crate::summary::account_wait::Waiting::new(wait, None));
                }
                keep_dispatched(&session);
                let before = session.clone();
                let before_row = before.summarizer_projection().row(NOW);
                assert_eq!(
                    before_row["summarizer"]["state"],
                    if account || person {
                        "waiting"
                    } else {
                        "paused"
                    },
                    "{case}: {before_row}"
                );
                assert_eq!(before.wrapup_retry_deadline().is_some(), deadline, "{case}");

                let _follow = session
                    .restart_follow(&settings, &crate::stop_session::Sessions::default())
                    .expect("followed");
                let projection = session.summarizer_projection();
                assert_eq!(projection.wait, None, "{case}");
                let row = projection.row(NOW);
                assert_eq!(row["summarizer"]["state"], "running", "{case}: {row}");
                assert!(
                    row["summarizer"].get("on").is_none()
                        && row["summarizer"].get("until_ms").is_none(),
                    "{case}: {row}"
                );
                assert!(session.wrapup_retry_deadline().is_none(), "{case}");

                session
                    .summary_finished(&client, &settings, Ok(None), NOW)
                    .await;
                assert!(changed_fields(&before, &session).is_empty(), "{case}");
                assert_eq!(
                    session.summarizer_projection().row(NOW),
                    before_row,
                    "{case}"
                );
                assert_eq!(
                    session.wrapup_retry_deadline(),
                    before.wrapup_retry_deadline(),
                    "{case}"
                );
            }
        })
        .await;
}

/// A chat whose last summary waits to be stored follows nothing at Setup:
/// the stored summary comes first, and the record stays for a later pass.
#[tokio::test]
async fn a_chat_with_a_summary_waiting_to_be_stored_follows_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    keep_dispatched(&session);
    let result = published(&session, 1, 5);
    let recall = session.publication_recall(&result.validated, NOW);
    session.pending_publication = Some(Box::new(PendingPublication {
        result,
        recall,
        error: String::new(),
        previous_through: None,
    }));
    assert!(session
        .restart_follow(&settings, &crate::stop_session::Sessions::default())
        .is_none());
    assert!(!session.summarizing);
    assert_eq!(visits(&session), None, "the record is not touched");
}

/// A chat whose preset has no summarizer follows nothing at Setup.
#[tokio::test]
async fn a_chat_without_a_summarizer_follows_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    keep_dispatched(&session);
    session.features.summarizer = false;
    assert!(session
        .restart_follow(&settings, &crate::stop_session::Sessions::default())
        .is_none());
    assert!(!session.summarizing);
    assert_eq!(visits(&session), None, "the record is not touched");
}

/// A stop admitted after a followed run's give-up asked for one finds the
/// follow ended (the follow's own test of the same name shows its reply):
/// the session gets the give-up, which changes nothing in the chat, and then
/// the stop of a chat with no run. That stop, as for any idle chat, stops a
/// saved wrap-up's retries, so neither its timer nor the pending wrap-up
/// starts a run again; it gives the chat's ordinary passes no rest, so the
/// next one may send the chunk again.
#[tokio::test(start_paused = true)]
async fn a_stop_admitted_after_the_give_up_asked_finds_the_follow_ended() {
    let client = Client::new(Answer::RefuseSend);
    crate::summary::account_wait::TEST_NOW_MS
        .scope(NOW, async {
            let dir = tempfile::tempdir().unwrap();
            let (mut session, settings) = session(dir.path());
            with_wrapup(&mut session);
            keep_dispatched_as(&session, true, None);
            let before = session.clone();
            let _follow = session
                .restart_follow(&settings, &crate::stop_session::Sessions::default())
                .expect("followed");
            session
                .summary_finished(&client, &settings, Ok(None), NOW)
                .await;
            assert!(changed_fields(&before, &session).is_empty());
            // The stop's job on the session worker, for a chat with no run.
            session.stop_wrapup_retry();
            // As the session worker does after each job.
            session.restore_wrapup_retry_schedule(NOW);
            assert!(session.wrapup_retry_deadline().is_none(), "no timer");
            assert!(
                session.pending_wrapup_summary(&settings).is_none(),
                "no wrap-up run"
            );
            let next = session
                .summary_due(&settings)
                .expect("the ordinary pass is not held");
            assert!(next.follow.is_none(), "a sent run");
            // With a wrap-up saved, the ordinary pass of a notice is the
            // wrap-up's run, as after any idle chat's stop: the stop holds
            // only the timer's and the pending wrap-up's retries.
            assert_eq!(next.trigger, Some("wrapup"));
        })
        .await;
}

/// A "Summarize history" accepted while a followed wrap-up run is in flight
/// is a new wrap-up, which that run did not start for: the run's publication
/// does not count as the new wrap-up's run, as for a sent run in flight.
#[tokio::test(start_paused = true)]
async fn a_wrapup_accepted_during_a_followed_wrapup_run_is_not_counted_for_it() {
    use cortexkit_role_user_commands as wire;

    crate::summary::account_wait::TEST_NOW_MS
        .scope(NOW, async {
            let dir = tempfile::tempdir().unwrap();
            let (mut session, settings) = session(dir.path());
            with_wrapup(&mut session);
            keep_dispatched_as(&session, true, None);
            let _follow = session
                .restart_follow(&settings, &crate::stop_session::Sessions::default())
                .expect("followed");

            let preview = session.wrapup_preview(&settings, 0);
            assert!(preview.available, "{preview:?}");
            let mut request = wire::ModulePreviewRequest::new(
                "wrapup",
                wire::Subject::session(wire::SessionRef::new(
                    &session.key.runner,
                    &session.key.harness,
                    &session.key.session,
                )),
                Default::default(),
                wire::Caller::new("desktop", "operator_app"),
            );
            request
                .args
                .insert("messages_to_keep".into(), serde_json::json!(0));
            let run = wire::ModuleRunRequest::new(request, preview.version, "during-the-follow");
            assert_eq!(
                session
                    .wrapup_command_run(&settings, &run, "digest".into())
                    .unwrap()
                    .outcome,
                "scheduled"
            );

            let client =
                Client::new(Answer::RefuseSend).with_entries(session.index.entries().to_vec());
            let result = published(&session, 1, 5);
            session
                .summary_finished(&client, &settings, Ok(Some(result)), NOW)
                .await;
            assert_eq!(session.summarized_through(), Some(4), "published");
            let runs_done = session
                .summarizer_status
                .as_ref()
                .and_then(|status| status.wrapup.as_ref())
                .map(|wrapup| wrapup.runs_done);
            assert_eq!(runs_done, Some(0), "not the new wrap-up's run");
        })
        .await;
}

/// The send record's state and its counted visits.
fn record_of(chat: &Session) -> (String, Option<i64>) {
    chat.db
        .as_ref()
        .unwrap()
        .with_connection(|conn| {
            conn.query_row(
                "SELECT state, json_extract(request_json, '$.recoveryVisits') FROM memory_stage_attempts",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
        })
        .unwrap()
}

/// Admit a stop of `chat` in `sessions` whose job its worker has not run
/// yet, as a stop queued behind a Setup is: its wrap-up mark is held until
/// the returned mark is dropped. Returns the mark, the checkpoint that lets
/// the stop answer, and the stop's task.
async fn admit_stop_behind_setup(
    sessions: &Arc<crate::stop_session::Sessions>,
    chat: &Session,
    request: String,
) -> (
    crate::stop_session::WrapupStop,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<Arc<cortexkit_role_tool_provider::stop_session::StopSessionReply>>,
) {
    let (mark_send, mark_recv) = tokio::sync::oneshot::channel();
    let (checkpoint_send, checkpoint_recv) = tokio::sync::oneshot::channel();
    let stop = tokio::spawn({
        let sessions = sessions.clone();
        let owner = chat.key.clone();
        async move {
            sessions
                .stop_with(owner, request, move |mark| {
                    let _ = mark_send.send(mark);
                    Some(checkpoint_recv)
                })
                .await
        }
    });
    (mark_recv.await.unwrap(), checkpoint_send, stop)
}

/// A stop can be admitted and its job queued behind a Setup that is
/// running: the stop found no summary work of the chat, but it is admitted.
/// None of Setup's five give-ups writes then: the record stays exactly as it
/// was (no mark, no visit, no floor lift given back). Once the stop's job
/// has run, the chat's next Setup gives the record up by the ordinary rules.
#[tokio::test(start_paused = true)]
async fn final_setup_give_ups_observe_a_stop_admitted_before_setup() {
    use crate::stop_session::Sessions;

    #[derive(Clone, Copy, Debug)]
    enum SetupEnd {
        Retry,
        Visits,
        Age,
        Incomplete,
        ChunkMoved,
    }

    let lift = turn_one::FloorLift {
        mark: Some((1, "m1".into())),
        lifted_before: Some("previous-prompt".into()),
    };
    let mut observed = Vec::new();
    for end in [
        SetupEnd::Retry,
        SetupEnd::Visits,
        SetupEnd::Age,
        SetupEnd::Incomplete,
        SetupEnd::ChunkMoved,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (mut chat, settings) = session(dir.path());
        keep_dispatched_as(&chat, false, Some(lift.clone()));
        match end {
            SetupEnd::Retry => chat.db.as_ref().unwrap().with_connection(|conn| {
                conn.execute(
                    "UPDATE memory_stage_attempts SET child_session_id='child:retry1'",
                    [],
                )
                .map(|_| ())
            }),
            SetupEnd::Visits => chat.db.as_ref().unwrap().with_connection(|conn| {
                conn.execute(
                    "UPDATE memory_stage_attempts SET request_json=json_set(request_json, '$.recoveryVisits', 3)",
                    [],
                )
                .map(|_| ())
            }),
            SetupEnd::Age => chat.db.as_ref().unwrap().with_connection(|conn| {
                conn.execute("UPDATE memory_stage_attempts SET started_at=0", [])
                    .map(|_| ())
            }),
            SetupEnd::Incomplete => chat.db.as_ref().unwrap().with_connection(|conn| {
                conn.execute(
                    "UPDATE memory_stage_attempts SET request_json=json_remove(request_json, '$.sendDigest')",
                    [],
                )
                .map(|_| ())
            }),
            SetupEnd::ChunkMoved => {
                chat.cut = Some(1);
                Ok(())
            }
        }
        .unwrap();
        let record_before = record_of(&chat);
        let floor_before = (
            chat.floor_pending_for.clone(),
            chat.floor_lifted_for.clone(),
        );

        let sessions = Arc::new(Sessions::default());
        let (mark, checkpoint, stop) =
            admit_stop_behind_setup(&sessions, &chat, format!("stop-before-{end:?}")).await;
        let request = chat.restart_follow(&settings, &sessions);
        assert!(
            request.is_none(),
            "{end:?}: a Setup-only end starts no followed run"
        );
        let kept = record_of(&chat);
        let floor = (
            chat.floor_pending_for.clone(),
            chat.floor_lifted_for.clone(),
        );
        observed.push((end, kept.0.clone()));
        assert_eq!(kept, record_before, "{end:?}: no mark and no visit");
        assert_eq!(floor, floor_before, "{end:?}: no floor lift given back");
        let _ = checkpoint.send(());
        let reply = stop.await.unwrap();
        assert!(
            reply.items.is_empty(),
            "{end:?}: Setup had registered no run when the stop was admitted"
        );
        // The stop's job has run; the chat's next Setup decides.
        drop(mark);
        assert!(chat.restart_follow(&settings, &sessions).is_none());
        let (state, _) = record_of(&chat);
        assert_eq!(state, "superseded", "{end:?}: the next Setup gives it up");
        assert_eq!(chat.floor_pending_for, lift.mark, "{end:?}");
        assert_eq!(chat.floor_lifted_for, lift.lifted_before, "{end:?}");
    }

    println!("FINAL_SETUP_STOP|{observed:?}");
    assert!(
        observed.iter().all(|(_, state)| state == "dispatched"),
        "a stop admitted before each Setup give-up's write must keep its record: {observed:?}"
    );
}

/// A Setup that meets a stop admitted before it, for a record it would
/// follow, follows nothing and counts no visit; the chat is not left busy.
/// Once the stop's job has run, the chat's next Setup follows the record by
/// the ordinary rules, counting its first visit.
#[tokio::test(start_paused = true)]
async fn a_record_a_pending_stop_kept_at_setup_is_followed_at_the_chats_next_setup() {
    use crate::stop_session::Sessions;

    let dir = tempfile::tempdir().unwrap();
    let (mut chat, settings) = session(dir.path());
    keep_dispatched(&chat);
    let before = record_of(&chat);
    let sessions = Arc::new(Sessions::default());
    let (mark, checkpoint, stop) =
        admit_stop_behind_setup(&sessions, &chat, "stop-before-follow".into()).await;
    assert!(chat.restart_follow(&settings, &sessions).is_none());
    assert_eq!(record_of(&chat), before, "no visit counted");
    assert!(!chat.summarizing && chat.following_restart.is_none());
    let _ = checkpoint.send(());
    assert!(stop.await.unwrap().items.is_empty());
    drop(mark);

    let request = chat
        .restart_follow(&settings, &sessions)
        .expect("the next Setup follows the record");
    assert!(request.follow.is_some());
    assert_eq!(record_of(&chat), ("dispatched".into(), Some(1)));
}

/// Every session-side summary launcher is held while the follow is in flight,
/// including a retry deadline that was captured before the follow hid it.
#[tokio::test(start_paused = true)]
async fn final_no_sent_summary_starts_beside_a_follow_from_notice_wrapup_or_timer() {
    let client = Client::new(Answer::RefuseSend);
    crate::summary::account_wait::TEST_NOW_MS
        .scope(NOW, async {
            let dir = tempfile::tempdir().unwrap();
            let (mut chat, settings) = session(dir.path());
            with_wrapup(&mut chat);
            keep_dispatched_as(&chat, true, None);
            let old_deadline = chat.wrapup_retry_deadline().expect("pre-follow timer");
            let _follow = chat
                .restart_follow(&settings, &crate::stop_session::Sessions::default())
                .expect("followed");

            assert!(
                chat.summary_due(&settings).is_none(),
                "notice/wrap-up planner"
            );
            assert!(
                chat.pending_numbers_summary(&settings).is_none(),
                "numbers drain"
            );
            assert!(
                chat.pending_wrapup_summary(&settings).is_none(),
                "wrap-up drain"
            );
            assert!(
                chat.fire_wrapup_retry(&settings, old_deadline, old_deadline.at_ms)
                    .is_none(),
                "the already-armed timer starts no second run"
            );
            assert!(chat.summarizing && chat.following_restart.is_some());

            chat.summary_finished(&client, &settings, Ok(None), old_deadline.at_ms)
                .await;
            chat.restore_wrapup_retry_schedule(old_deadline.at_ms);
            let next = chat
                .pending_wrapup_summary(&settings)
                .expect("the ordinary path sends after the give-up");
            assert!(next.follow.is_none());
            assert!(
                chat.summary_due(&settings).is_none(),
                "only one sent run starts"
            );
        })
        .await;
}

/// A person's new wrap-up accepted during the follow is saved, but its run
/// cannot start until the follow ends. A give-up then leaves exactly the
/// ordinary sent run for the new target.
#[tokio::test(start_paused = true)]
async fn final_wrapup_accepted_during_a_follow_does_not_start_beside_it_or_on_its_give_up() {
    use cortexkit_role_user_commands as wire;

    let client = Client::new(Answer::RefuseSend);
    crate::summary::account_wait::TEST_NOW_MS
        .scope(NOW, async {
            let dir = tempfile::tempdir().unwrap();
            let (mut chat, settings) = session(dir.path());
            with_wrapup(&mut chat);
            keep_dispatched_as(&chat, true, None);
            let _follow = chat
                .restart_follow(&settings, &crate::stop_session::Sessions::default())
                .expect("followed");
            let preview = chat.wrapup_preview(&settings, 0);
            let mut request = wire::ModulePreviewRequest::new(
                "wrapup",
                wire::Subject::session(wire::SessionRef::new(
                    &chat.key.runner,
                    &chat.key.harness,
                    &chat.key.session,
                )),
                Default::default(),
                wire::Caller::new("desktop", "operator_app"),
            );
            request
                .args
                .insert("messages_to_keep".into(), serde_json::json!(0));
            let run = wire::ModuleRunRequest::new(request, preview.version, "final-during-follow");
            assert_eq!(
                chat.wrapup_command_run(&settings, &run, "digest".into())
                    .unwrap()
                    .outcome,
                "scheduled"
            );
            assert!(chat.pending_wrapup_summary(&settings).is_none());
            chat.summary_finished(&client, &settings, Ok(None), NOW)
                .await;
            assert!(!chat.summarizing && chat.following_restart.is_none());
            // The worker's schedule restoration does not itself launch a run.
            chat.restore_wrapup_retry_schedule(NOW);
            assert!(!chat.summarizing);
            let next = chat
                .pending_wrapup_summary(&settings)
                .expect("one new sent run");
            assert!(next.follow.is_none());
            assert_eq!(next.trigger, Some("wrapup"));
        })
        .await;
}

/// A followed run that ends in a stop must make the same start writes as the
/// uninterrupted sender. In particular, the old account wait is marked
/// retried and the retry's materialized wait is cleared before the stop arms
/// its stopped state.
#[tokio::test(start_paused = true)]
async fn final_followed_stop_applies_the_sent_start_writes_to_existing_waits() {
    let client = Client::new(Answer::RefuseSend);
    crate::summary::account_wait::TEST_NOW_MS
        .scope(NOW, async {
            let dir = tempfile::tempdir().unwrap();
            let (mut chat, settings) = session(dir.path());
            with_wrapup(&mut chat);
            chat.account_wait = Some(crate::summary::account_wait::Waiting::new(
                wait_until(NOW + 60_000),
                None,
            ));
            chat.move_wrapup_deadline_to_wait();
            assert!(chat.wrapup_retry.as_ref().unwrap().waiting().is_some());
            keep_dispatched_as(&chat, true, None);
            let _follow = chat
                .restart_follow(&settings, &crate::stop_session::Sessions::default())
                .expect("followed");
            chat.summary_finished(
                &client,
                &settings,
                Err(run::SummaryError::SessionStopped(Box::new(
                    run::SummaryError::Failed("stopped".into()),
                ))),
                NOW,
            )
            .await;
            assert!(chat.account_wait.as_ref().unwrap().retried);
            assert!(chat.wrapup_retry.as_ref().unwrap().waiting().is_none());
            assert!(chat.wrapup_retry.as_ref().unwrap().stopped());
        })
        .await;
}

// A sent run's whole summary state, printed at every step of the cases
// below, so a build before runs were followed and this one can be compared
// line by line: following runs must change nothing for a run this process
// sent.

fn final_sent_publication(session: &Session, from: u64, until: u64) -> run::Summarized {
    let compartment = serde_json::from_value(serde_json::json!({
        "sequence": session.summaries.len(), "start_message": from, "end_message": until - 1,
        "start_message_id": format!("m{from}"), "end_message_id": format!("m{}", until - 1),
        "title": "Earlier work", "content": "A summary of the earlier work.", "p1": "Earlier work."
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

fn final_sent_snapshot(session: &Session) -> serde_json::Value {
    let run_start = session.run_start.as_ref().map(|start| {
        serde_json::json!({
            "emergency": start.emergency,
            "lift": start.lift.as_ref().map(|lift| serde_json::json!({
                "mark": lift.mark,
                "lifted_before": lift.lifted_before,
            })),
        })
    });
    serde_json::json!({
        "durable": serde_json::to_value(session.durable()).unwrap(),
        "account_wait": format!("{:?}", session.account_wait),
        "summarizing": session.summarizing,
        "following_restart": session.following_restart.is_some(),
        "run_start": run_start,
        "reservation": format!("{:?}", session.reservation),
        "wrapup_attempt": session.wrapup_attempt,
        "routing_not_ready_streak": session.routing_not_ready_streak,
        "app_rounds_without_result": session.app_rounds_without_result,
        "last_served_ms": session.last_served_ms,
        "summarizer_wait": session.summarizer_wait(),
        "wrapup_retry_deadline": format!("{:?}", session.wrapup_retry_deadline()),
        "projection": session.summarizer_projection().row(NOW),
    })
}

fn final_sent_print(case: &str, step: &str, session: &Session) {
    println!(
        "FINAL_SENT|{}|{}|{}",
        case,
        step,
        serde_json::to_string(&final_sent_snapshot(session)).unwrap()
    );
    if step.contains("started") || step == "in_flight" {
        assert!(session.summarizing, "{case}/{step}: sent run is in flight");
        if let Some(wait) = &session.account_wait {
            assert!(
                wait.retried,
                "{case}/{step}: the sent start marks its wait retried"
            );
        }
        if let Some(retry) = &session.wrapup_retry {
            assert!(
                retry.next().is_none(),
                "{case}/{step}: the sent start clears the old timer"
            );
        }
    }
    assert!(
        !session.following_restart.is_some(),
        "a sent run must never arm the followed-run wait/timer exception"
    );
}

#[tokio::test(start_paused = true)]
async fn final_sent_run_state_transcript() {
    crate::summary::account_wait::TEST_NOW_MS
        .scope(NOW, async {
            let client = Client::new(Answer::RefuseSend);

            let dir = tempfile::tempdir().unwrap();
            let (mut chat, settings) = session(dir.path());
            let _request = chat.begin_summary(&settings, 1, 5, false, false);
            final_sent_print("ordinary", "started", &chat);
            let client_with_entries =
                Client::new(Answer::RefuseSend).with_entries(chat.index.entries().to_vec());
            let answer = final_sent_publication(&chat, 1, 5);
            chat.summary_finished(&client_with_entries, &settings, Ok(Some(answer)), NOW)
                .await;
            final_sent_print("ordinary", "published", &chat);

            let dir = tempfile::tempdir().unwrap();
            let (mut chat, settings) = session(dir.path());
            with_wrapup(&mut chat);
            let _request = chat.wrapup_summary_due(&settings).expect("wrap-up run");
            final_sent_print("wrapup", "started", &chat);
            let client_with_entries =
                Client::new(Answer::RefuseSend).with_entries(chat.index.entries().to_vec());
            let answer = final_sent_publication(&chat, 1, 5);
            chat.summary_finished(&client_with_entries, &settings, Ok(Some(answer)), NOW)
                .await;
            final_sent_print("wrapup", "published", &chat);

            let dir = tempfile::tempdir().unwrap();
            let (mut chat, settings) = session(dir.path());
            with_wrapup(&mut chat);
            let _request = chat
                .wrapup_summary_due(&settings)
                .expect("first wrap-up run");
            final_sent_print("failed_retry", "first_started", &chat);
            chat.summary_finished(
                &client,
                &settings,
                Err(run::SummaryError::Failed("boom".into())),
                NOW,
            )
            .await;
            final_sent_print("failed_retry", "first_failed", &chat);
            let deadline = chat.wrapup_retry_deadline().expect("retry armed");
            let _request = chat
                .fire_wrapup_retry(&settings, deadline, deadline.at_ms)
                .expect("retry run");
            final_sent_print("failed_retry", "retry_started", &chat);
            chat.summary_finished(
                &client,
                &settings,
                Err(run::SummaryError::NeverRan(wait_until(NOW + 120_000))),
                deadline.at_ms,
            )
            .await;
            final_sent_print("failed_retry", "retry_never_ran", &chat);

            for (case, cause, person) in [
                (
                    "account_wait",
                    crate::summary::account_wait::Cause::AccountLimit,
                    None,
                ),
                (
                    "capacity_wait",
                    crate::summary::account_wait::Cause::RunnerCapacity,
                    None,
                ),
                (
                    "person_wait",
                    crate::summary::account_wait::Cause::SignIn,
                    Some("sign in again".to_owned()),
                ),
            ] {
                let dir = tempfile::tempdir().unwrap();
                let (mut chat, settings) = session(dir.path());
                let mut prior = wait_until(NOW + 60_000);
                prior.cause = cause;
                prior.person_ending = person.clone();
                chat.account_wait = Some(crate::summary::account_wait::Waiting::new(prior, None));
                let _request = chat.begin_summary(&settings, 1, 5, false, false);
                final_sent_print(case, "in_flight", &chat);
                let mut ended = wait_until(NOW + 90_000);
                ended.cause = cause;
                ended.person_ending = person;
                chat.summary_finished(
                    &client,
                    &settings,
                    Err(run::SummaryError::AccountWait(ended)),
                    NOW,
                )
                .await;
                final_sent_print(case, "ended", &chat);
            }

            let dir = tempfile::tempdir().unwrap();
            let (mut chat, settings) = session(dir.path());
            with_wrapup(&mut chat);
            let _request = chat
                .wrapup_summary_due(&settings)
                .expect("wrap-up run to stop");
            final_sent_print("stopped", "started", &chat);
            chat.summary_finished(
                &client,
                &settings,
                Err(run::SummaryError::SessionStopped(Box::new(
                    run::SummaryError::Failed("stopped".into()),
                ))),
                NOW,
            )
            .await;
            final_sent_print("stopped", "ended", &chat);

            let dir = tempfile::tempdir().unwrap();
            let (mut chat, settings) = session(dir.path());
            let _request = chat.begin_summary(&settings, 1, 5, false, false);
            final_sent_print("unsent", "started", &chat);
            chat.summary_finished(
                &client,
                &settings,
                Err(run::SummaryError::NeverRan(wait_until(NOW + 60_000))),
                NOW,
            )
            .await;
            final_sent_print("unsent", "ended", &chat);
        })
        .await;
}
