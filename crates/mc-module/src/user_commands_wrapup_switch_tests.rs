//! The harness switch's `wrapup.start` on the chat's own session: it accepts
//! a wrap-up of everything up to the newest message, keeps a saved target
//! that is already that one (with its retry budget) and replaces any other,
//! names why it cannot start, and first brings a chat restored from its
//! saved state up to date with reads only.

use super::wrapup::{publish, schedule};
use super::*;
use crate::session::wrapup_switch::{SwitchWrapup, SwitchWrapupRefusal};

fn ready() -> (Session, Client, Settings) {
    let (mut session, client, settings) = super::wrapup::ready();
    session.workdir = Some("/project".into());
    (session, client, settings)
}

fn saved(session: &Session) -> Value {
    serde_json::to_value(session.durable()).unwrap()
}

/// A session restored from `durable`, with `entries` read back into its
/// index, as a worker restores one before Setup.
fn restored(durable: crate::store::Durable, entries: Vec<Entry>) -> Session {
    let (mut session, _, _) = ready();
    session.restore(durable);
    session.index.extend(entries);
    session.index_ready = true;
    session
}

#[tokio::test]
async fn wrapup_start_accepts_once_and_then_keeps_its_own_target() {
    let (mut session, _client, settings) = ready();
    let first = session.switch_wrapup_start(&settings).unwrap();
    assert_eq!(
        first,
        SwitchWrapup::Scheduled {
            total_messages: 24,
            fresh: true
        }
    );
    let target = saved(&session)["wrapup_target"].clone();
    let retry = saved(&session)["wrapup_retry"].clone();
    assert!(!target.is_null());
    assert_eq!(
        session.switch_wrapup_start(&settings).unwrap(),
        SwitchWrapup::Scheduled {
            total_messages: 24,
            fresh: false
        }
    );
    assert_eq!(saved(&session)["wrapup_target"], target);
    assert_eq!(saved(&session)["wrapup_retry"], retry);
    assert!(session.pending_wrapup_summary(&settings).is_some());
}

/// After a restart the first call finds the saved target: the same target
/// (here this service's own) is kept with its retry budget; another one (a
/// person's wrap-up that keeps 20 messages) is replaced.
#[tokio::test]
async fn after_a_restart_a_saved_target_is_kept_only_when_it_is_this_one() {
    for (person_keep, kept) in [(None, true), (Some(20), false)] {
        let (mut session, client, settings) = ready();
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::store::Store::open(&dir.path().join("sessions.db")).unwrap());
        session.set_store(Some(store.clone()));
        match person_keep {
            None => {
                session.switch_wrapup_start(&settings).unwrap();
            }
            Some(keep) => {
                schedule(&mut session, &client, &settings, keep).await;
            }
        }
        let before = store.load(&session.key).unwrap();
        let mut after = restored(before.clone(), session.index.entries().to_vec());
        after.set_store(Some(store.clone()));
        let answer = after.switch_wrapup_start(&settings).unwrap();
        assert_eq!(
            answer,
            SwitchWrapup::Scheduled {
                total_messages: 24,
                fresh: !kept
            },
            "{person_keep:?}"
        );
        let target = &saved(&after)["wrapup_target"];
        assert_eq!(target["last_mid"], "m24", "{person_keep:?}");
        if kept {
            assert_eq!(
                saved(&after)["wrapup_retry"],
                serde_json::to_value(&before).unwrap()["wrapup_retry"]
            );
        }
    }
}

/// Regression test: a person's wrap-up that keeps 20 messages is running
/// when `wrapup.start` comes. It is replaced, so the wrap-up ends with
/// nothing left unsummarized and a repeat answers `nothing_to_do`, instead of
/// answering `scheduled` for a target that leaves 20 messages raw (which
/// `move.check` would then report as an obstacle, for ever).
#[tokio::test]
async fn a_persons_wrapup_that_keeps_messages_is_replaced_and_ends_with_nothing_left() {
    let (mut session, client, settings) = ready();
    schedule(&mut session, &client, &settings, 20).await;
    session.summarizing = true;
    assert_eq!(
        session.switch_wrapup_start(&settings).unwrap(),
        SwitchWrapup::Scheduled {
            total_messages: 24,
            fresh: true
        }
    );
    session.summarizing = false;
    publish(&mut session, &client, &settings, 1, 25).await;
    assert_eq!(
        session.switch_wrapup_start(&settings).unwrap(),
        SwitchWrapup::NothingToDo {
            through_message_id: Some("m24".into())
        }
    );
}

#[tokio::test]
async fn each_state_that_stops_a_wrapup_gives_its_reason() {
    type Change = fn(&mut Session);
    let cases: [(&str, Change, SwitchWrapupRefusal); 7] = [
        (
            "tools only",
            |s| s.tools_only = true,
            SwitchWrapupRefusal::NotCompacting,
        ),
        (
            "suspended",
            |s| s.suspended = true,
            SwitchWrapupRefusal::Suspended,
        ),
        (
            "index",
            |s| s.index_ready = false,
            SwitchWrapupRefusal::IndexNotReady,
        ),
        (
            "view unknown",
            |s| s.latest_unknown = true,
            SwitchWrapupRefusal::ViewUnknown,
        ),
        (
            "view pending",
            |s| {
                s.latest_unknown = true;
                s.adoption_retry = Some((
                    tokio::time::Instant::now() + std::time::Duration::from_secs(60),
                    1,
                ));
            },
            SwitchWrapupRefusal::ViewPending,
        ),
        (
            "behind",
            |s| s.transcript_behind = Some(3),
            SwitchWrapupRefusal::TranscriptBehind,
        ),
        (
            "no summarizer",
            |s| s.features.summarizer = false,
            SwitchWrapupRefusal::SummarizerDisabled,
        ),
    ];
    for (name, change, expected) in cases {
        let (mut session, _, settings) = ready();
        change(&mut session);
        let before = saved(&session);
        assert_eq!(
            session.switch_wrapup_start(&settings),
            Err(expected),
            "{name}"
        );
        assert_eq!(saved(&session), before, "{name}: a refusal changed state");
    }
    let (mut session, _, settings) = ready();
    session.index = Default::default();
    assert!(matches!(
        session.switch_wrapup_start(&settings),
        Ok(SwitchWrapup::NothingToDo { .. })
    ));
}

/// A chat restored from its saved state after it had a view applied (its
/// applied view is unknown since the restart) is brought up to date by a
/// transcript read and a read of the applied view, and the wrap-up starts.
/// Nothing is sent to the runner but those reads.
#[tokio::test]
async fn a_cold_chat_is_brought_up_to_date_by_reads_and_wrapped_up() {
    let (session, client, settings) = ready();
    *client.entries.lock().unwrap() = session.index.entries().to_vec();
    let mut durable = session.durable();
    durable.version = 3;
    let (mut cold, _, _) = ready();
    cold.restore(durable);
    assert!(cold.latest_unknown && !cold.index_ready);
    *client.applied.lock().unwrap() = Some(AppliedViewAnswer::new());
    cold.switch_bring_up(&client).await;
    assert!(cold.index_ready && !cold.latest_unknown);
    assert_eq!(
        cold.switch_wrapup_start(&settings).unwrap(),
        SwitchWrapup::Scheduled {
            total_messages: 24,
            fresh: true
        }
    );
    assert!(!client.reads.lock().unwrap().is_empty());
    assert_eq!(
        cold.runner_reads
            .applied_view
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    assert!(client.offered.lock().unwrap().is_empty(), "a view was sent");
    assert!(client.sent.lock().unwrap().is_empty(), "a turn was sent");
}

/// The applied-view read fails once: the chat is not ready (a later call
/// reads again), and the repeat succeeds.
#[tokio::test]
async fn a_failed_applied_view_read_is_read_again_by_the_next_call() {
    let (session, client, settings) = ready();
    *client.entries.lock().unwrap() = session.index.entries().to_vec();
    let mut durable = session.durable();
    durable.version = 3;
    let (mut cold, _, _) = ready();
    cold.restore(durable);
    *client.applied.lock().unwrap() = Some(AppliedViewAnswer::new());
    *client.fail_applied_view.lock().unwrap() = true;
    cold.switch_bring_up(&client).await;
    let refusal = cold.switch_wrapup_start(&settings).unwrap_err();
    assert!(
        matches!(
            refusal,
            SwitchWrapupRefusal::ViewUnknown | SwitchWrapupRefusal::ViewPending
        ),
        "{refusal:?}"
    );
    *client.fail_applied_view.lock().unwrap() = false;
    cold.switch_bring_up(&client).await;
    assert!(matches!(
        cold.switch_wrapup_start(&settings),
        Ok(SwitchWrapup::Scheduled { .. })
    ));
}

/// While an adoption waits after a failed read, repeated calls read nothing
/// and leave the wait as it is.
#[tokio::test]
async fn calls_during_an_adoption_backoff_read_nothing_and_keep_it() {
    let (mut session, client, settings) = ready();
    let due = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    session.latest_unknown = true;
    session.index_ready = false;
    session.adoption_retry = Some((due, 2));
    for _ in 0..3 {
        session.switch_bring_up(&client).await;
        // A deferred adoption leaves the index not ready too; either reason
        // is `not_ready` with `retry: true` on the wire.
        assert_eq!(
            session.switch_wrapup_start(&settings),
            Err(SwitchWrapupRefusal::IndexNotReady)
        );
    }
    assert!(client.reads.lock().unwrap().is_empty());
    assert_eq!(
        session
            .runner_reads
            .applied_view
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    assert_eq!(session.adoption_retry, Some((due, 2)));
}

/// A person who asks for the switch's very target again leaves it the
/// switch's; one who keeps messages replaces it, as any second command does.
#[tokio::test]
async fn a_persons_wrapup_to_the_switchs_target_keeps_the_switchs_mark() {
    for (keep, switch) in [(0, true), (20, false)] {
        let (mut session, client, settings) = ready();
        session.switch_wrapup_start(&settings).unwrap();
        schedule(&mut session, &client, &settings, keep).await;
        assert_eq!(
            session.wrapup_target.as_ref().unwrap().switch,
            switch,
            "keep {keep}"
        );
    }
    let (mut session, client, settings) = ready();
    schedule(&mut session, &client, &settings, 0).await;
    let person = saved(&session)["wrapup_target"].clone();
    assert_eq!(person, json!({"until": 25, "last_mid": "m24"}));
}

/// A wrap-up mark that can't be saved is not accepted: the answer says so,
/// and the person's wrap-up stays a person's.
#[tokio::test]
async fn a_takeover_that_cannot_be_saved_is_refused() {
    let (mut session, client, settings) = ready();
    let dir = tempfile::tempdir().unwrap();
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    store.set_save_fence(Box::new(|_| false));
    schedule(&mut session, &client, &settings, 0).await;
    session.set_store(Some(Arc::new(store)));
    assert_eq!(
        session.switch_wrapup_start(&settings),
        Err(SwitchWrapupRefusal::SaveFailed)
    );
    assert!(!session.wrapup_target.as_ref().unwrap().switch);
}

/// The build that ran before this mark existed still reads the row, and what
/// it writes back reads as a wrap-up without the mark.
#[test]
fn an_older_build_reads_the_switchs_target() {
    use crate::store::live_reader;
    let (mut session, _client, settings) = ready();
    session.switch_wrapup_start(&settings).unwrap();
    let row = serde_json::to_string(&session.durable()).unwrap();
    assert!(row.contains(r#""switch":true"#), "{row}");
    let old: live_reader::Durable = serde_json::from_str(&row).unwrap();
    let target = old.wrapup_target.as_ref().unwrap();
    assert_eq!((target.until, target.last_mid.as_str()), (25, "m24"));
    let back: crate::store::Durable =
        serde_json::from_str(&serde_json::to_string(&old).unwrap()).unwrap();
    assert!(!back.wrapup_target.unwrap().switch);
}

/// On a model that signs its thinking against the messages before it, a
/// rebuild has to drop the thinking it edits in front of. The switch's view
/// is the very view a ride for a changed prefix builds, also while a turn's
/// heavy thinking holds every ordinary rebuild back.
#[tokio::test]
async fn the_switchs_view_treats_bound_thinking_as_a_ride_for_a_changed_prefix_does() {
    let (mut session, client, settings) = ready();
    super::hold(&mut session);
    // `hold` adds the thinking at ordinal 3; here it ends the transcript.
    session.index = Default::default();
    let (plain, _, _) = ready();
    let mut entries = plain.index.entries().to_vec();
    let mut last = entries.last().unwrap().clone();
    last.ordinal = 25;
    last.mid = "m25".into();
    last.parts.insert(
        0,
        serde_json::from_value(json!({
            "id":"r", "kind":"reasoning", "seal":"signed", "text_bytes":20000, "digest":""
        }))
        .unwrap(),
    );
    last.reasoning_tokens = Some(cortexkit_role_compaction::tokens::ReasoningTokens::new(
        5000, true,
    ));
    entries.push(last);
    session.index.extend(entries.clone());
    session.index_ready = true;
    *client.entries.lock().unwrap() = entries;
    assert!(session.signed_thinking_held(&session.pressure(), &settings));

    session.switch_wrapup_start(&settings).unwrap();
    publish(&mut session, &client, &settings, 1, 26).await;
    assert!(session.switch_view_pending());

    let mut ridden = session.clone();
    let ride = RideRequest::new(
        vec![RideCause::ModelChange],
        1_000,
        session.conditions.clone(),
    );
    let expected = ridden.ride(&settings, &ride).unwrap();
    session.hand_over_switch_view(&client, &settings).await;
    let offered = client.offered.lock().unwrap().clone();
    assert_eq!(offered.len(), 1);
    assert_eq!(offered[0].edits, expected.edits);
    assert!(
        offered[0].edits.iter().any(|edit| matches!(
            &edit.op,
            EditOp::Drop { mid, part: Some(part) } if mid == "m25" && part == "r"
        )),
        "{:?}",
        offered[0].edits
    );
}

/// At the execute threshold a finished summary builds a view at once. The
/// switch's last one leaves that to the full rebuild that follows it, so the
/// runner gets one view, not two.
#[tokio::test]
async fn the_last_summary_at_the_threshold_waits_for_the_switchs_view() {
    let (mut session, client, settings) = ready();
    session.conditions.last_prompt_tokens = Some(70_000);
    assert!(pass::at_execute(&session.pressure(), &settings));
    session.switch_wrapup_start(&settings).unwrap();
    publish(&mut session, &client, &settings, 1, 25).await;
    assert!(session.switch_view_pending());
    assert!(client.offered.lock().unwrap().is_empty());
    session.hand_over_switch_view(&client, &settings).await;
    assert!(!session.switch_view_pending());
    assert_eq!(client.offered.lock().unwrap().len(), 1);
}
