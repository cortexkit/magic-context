//! Guards of `wrapup.start` that the service's ordinary tests do not decide
//! alone: each test here fails when its guard is removed.

use super::wrapup_service_tests::{cold_chat, settle_wrapup, wrapup_params};
use super::*;
use crate::session::wrapup_switch::SwitchWrapupAnswer;

/// The worker map's gate: a chat a move holds gets no worker, even when the
/// service's own checks are passed (here, by asking the module directly, as
/// a request does that arrives just before the hold is taken). The answer
/// is the gate's refusal, and no worker is made.
#[tokio::test]
async fn a_worker_is_not_made_for_a_chat_a_move_holds() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    let _hold = fixture
        .module
        .journal()
        .hold_for_switch(
            &[("opencode2".to_owned(), "oc-synthetic".to_owned())],
            SwitchKind::Run,
            &destination(),
        )
        .unwrap();
    let answer = fixture.module.switch_wrapup(&source()).await.unwrap();
    assert!(
        matches!(&answer, SwitchWrapupAnswer::Gated(refusal) if refusal.code == crate::agent_data::SESSION_MOVING),
        "{answer:?}"
    );
    assert!(!fixture.module.has_worker("opencode2", "oc-synthetic"));
}

/// A move journal that cannot be read may name any chat: `wrapup.start`
/// answers `chat_held`, exactly as `move.check` does, not the gate's
/// `session_moving`.
#[tokio::test]
async fn an_unreadable_move_journal_holds_the_chat_as_a_check_answers_it() {
    let _serial = SERIAL.lock().await;
    let mut fixture = Fixture::new();
    let journal = fixture.path("agent-data-journal.json");
    std::fs::write(&journal, b"{ not json").unwrap();
    fixture.module = Module::with_journal(
        Runner(Arc::clone(&fixture.lists)),
        crate::pass::Settings::default(),
        Some(crate::context_db::ContextDb::open(&fixture.path("context.db")).unwrap()),
        Some(crate::store::Store::open(&fixture.path("sessions.db")).unwrap()),
        Arc::new(crate::agent_data::Journal::load(journal)),
        false,
    );
    let check = fixture.call(MOVE_CHECK, &forward("s1")).await.unwrap_err();
    assert_eq!(check.code, CHAT_HELD, "{check:?}");
    let wrapup = fixture
        .call(WRAPUP_START, &wrapup_params("w1"))
        .await
        .unwrap_err();
    assert_eq!(wrapup.code, CHAT_HELD, "{wrapup:?}");
    assert!(!fixture.module.has_worker("opencode2", "oc-synthetic"));
}

/// The service's own gate check answers a chat moved to another computer
/// (`session_moved`) even when this module keeps no saved state of it, as
/// after a release: without it the request would reach the worker map,
/// which holds nothing for the chat, and be answered `session_unknown`.
#[tokio::test]
async fn a_chat_moved_to_another_computer_is_answered_moved_without_saved_state() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::with_summary(false);
    fixture
        .module
        .journal()
        .change(|contents| {
            contents
                .session_mut("thalamus", "opencode2", "oc-synthetic")
                .released = Some(crate::agent_data::journal::Released {
                cut: "0123456789abcdef0123456789abcdef".into(),
                holder: "other-computer".into(),
                holder_box: None,
                archive: None,
            });
        })
        .unwrap();
    let refusal = fixture
        .call(WRAPUP_START, &wrapup_params("w1"))
        .await
        .unwrap_err();
    assert_eq!(
        refusal.code,
        crate::agent_data::SESSION_MOVED,
        "{refusal:?}"
    );
}

/// A chat whose worker is already up to date is not read again: a repeat
/// under another switch id answers from the worker without a transcript
/// or applied-view read.
#[tokio::test]
async fn a_repeat_on_a_chat_brought_up_already_reads_nothing() {
    let _serial = SERIAL.lock().await;
    let fixture = cold_chat().await;
    let first = settle_wrapup(&fixture, "w1").await.unwrap();
    assert_eq!(first["outcome"], "scheduled", "{first}");
    fixture.module.idle(&source()).await.unwrap();
    let reads = fixture.lists.reads.load(Ordering::SeqCst);
    let applied = fixture.lists.applied_reads.load(Ordering::SeqCst);
    assert!(reads > 0, "the first call brought the chat up by reading");
    let again = settle_wrapup(&fixture, "w2").await.unwrap();
    assert_eq!(again, first);
    assert_eq!(fixture.lists.reads.load(Ordering::SeqCst), reads);
    assert_eq!(fixture.lists.applied_reads.load(Ordering::SeqCst), applied);
}

/// Only a freshly accepted target starts a summary run at once. Here the
/// first run is still in flight when the module restarts, so the saved
/// target has no failed attempt and no retry yet: the same target found
/// saved after the restart is not fresh, and the call starts no run (the
/// chat's own timers take it from there).
#[tokio::test]
async fn a_saved_target_found_after_a_restart_starts_no_run() {
    let _serial = SERIAL.lock().await;
    let mut fixture = cold_chat().await;
    fixture.lists.selects_open.send_replace(false);
    assert_eq!(
        settle_wrapup(&fixture, "w1").await.unwrap()["outcome"],
        "scheduled"
    );
    // The accepted target's run has asked for its model and waits.
    while fixture.lists.selects.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    fixture.restart();
    assert_eq!(
        settle_wrapup(&fixture, "w2").await.unwrap()["outcome"],
        "scheduled"
    );
    // A run the call started would ask for its model on its own task.
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
    assert_eq!(fixture.lists.selects.load(Ordering::SeqCst), 1);
}
