//! `summarizer.watch` hears every change of what `summarizer.read` answers
//! for its chat through the real event path: the apps' own watch for row
//! changes, and the gate's changes for holds and moves. These tests make
//! real gate transitions and send no notice by hand.

use super::wrapup_service_tests::cold_chat;
use super::*;
use crate::agent_data::gate::Retired;

/// A failure bound only: a missing hint fails the test instead of hanging
/// it. A passing run never waits this long.
const BOUND: std::time::Duration = std::time::Duration::from_secs(30);

struct Watching {
    hinted: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    _task: tokio::task::JoinHandle<()>,
}

fn watched_chat() -> Chat {
    Chat {
        harness: "opencode2".into(),
        session: "oc-synthetic".into(),
        runner: "thalamus".into(),
    }
}

/// A watch of `chat` on the apps' real subscription, once it has read the
/// state it compares every later read with.
async fn watch(fixture: &Fixture, chat: &Chat) -> Watching {
    let subscription = summarizer_subscribe(&fixture.module, chat).await.unwrap();
    let (read, first) = tokio::sync::oneshot::channel();
    *wrapup::WATCH_FIRST_READ.lock().unwrap() = Some(read);
    let (hints, hinted) = tokio::sync::mpsc::unbounded_channel();
    let module = fixture.module.clone();
    let watched = chat.clone();
    let task = tokio::spawn(async move {
        watch_loop(&module, &watched, subscription, move |bytes| {
            let sent = hints.send(bytes).is_ok();
            async move { sent }
        })
        .await;
    });
    first.await.unwrap();
    Watching {
        hinted,
        _task: task,
    }
}

impl Watching {
    async fn hint(&mut self, what: &str) {
        let hint = tokio::time::timeout(BOUND, self.hinted.recv())
            .await
            .unwrap_or_else(|_| panic!("no hint after {what}"));
        assert_eq!(hint, Some(hint_bytes(&watched_chat())), "{what}");
    }

    /// No hint is waiting. Called right after an awaited hint, which the
    /// watch sends in order, so an earlier extra hint would be here.
    fn none(&mut self, what: &str) {
        assert!(self.hinted.try_recv().is_err(), "an extra hint: {what}");
    }
}

async fn state(fixture: &Fixture) -> Value {
    wrapup::summarizer_state(&fixture.module, &watched_chat()).await
}

/// A cold chat no worker holds: a move's run hold changes what
/// `summarizer.read` answers to `session_moving`, and the watch hints,
/// with no row change of the chat to wake it.
#[tokio::test]
async fn a_run_hold_wakes_a_real_watch_without_an_unrelated_row_change() {
    let _serial = SERIAL.lock().await;
    let fixture = cold_chat().await;
    assert!(!fixture.module.has_worker("opencode2", "oc-synthetic"));
    let chat = watched_chat();
    let mut watching = watch(&fixture, &chat).await;
    let before = state(&fixture).await;
    let _hold = fixture
        .module
        .journal()
        .hold_for_switch(
            &[("opencode2".to_owned(), "oc-synthetic".to_owned())],
            SwitchKind::Run,
            &destination(),
        )
        .unwrap();
    let after = state(&fixture).await;
    assert_ne!(before, after, "the run hold did not change the answer");
    assert_eq!(after, json!({"refused": crate::agent_data::SESSION_MOVING}));
    watching.hint("the run hold").await;
}

/// Each gate transition that changes the answer for the chat brings one
/// hint: a switch's hold turned into a run hold and let go, a retire's
/// hold taken and let go, an agent-data move's hold set and cleared, and a
/// real move of the chat to its end. A check's hold, which leaves the chat
/// served, and a hold of another chat bring none.
#[tokio::test]
async fn every_gate_transition_that_changes_the_answer_wakes_the_watch() {
    let _serial = SERIAL.lock().await;
    let fixture = cold_chat().await;
    let chat = watched_chat();
    let served = state(&fixture).await;
    let mut watching = watch(&fixture, &chat).await;
    let journal = fixture.module.journal();
    let names = [("opencode2".to_owned(), "oc-synthetic".to_owned())];

    // A check's hold: still served, no hint. Then the run hold: one hint.
    let guard = journal
        .hold_for_switch(&names, SwitchKind::Check, &destination())
        .unwrap();
    assert_eq!(state(&fixture).await, served);
    journal.upgrade_switch(&guard);
    watching.hint("the hold became a run hold").await;
    watching.none("the check's hold");
    // Another chat held: nothing for this one. Then the hold let go.
    let other = journal
        .hold_for_switch(
            &[("opencode2".to_owned(), "oc-other".to_owned())],
            SwitchKind::Run,
            &destination(),
        )
        .unwrap();
    drop(guard);
    watching.hint("the run hold let go").await;
    watching.none("another chat's hold");
    drop(other);
    assert_eq!(state(&fixture).await, served);

    // A retire decides about the chat id, then leaves it stored.
    let gate = journal.gate();
    gate.hold_retired("oc-synthetic", Retired::Deciding);
    watching.hint("a retire's hold").await;
    watching.none("a retire's hold");
    assert_ne!(state(&fixture).await, served);
    gate.release_retired("oc-synthetic");
    watching.hint("the retire let the chat go").await;
    watching.none("the retire let the chat go");
    assert_eq!(state(&fixture).await, served);

    // An install from another computer holds the chat, then ends.
    let moving = |moving: bool| {
        journal
            .change(|contents| {
                contents
                    .session_mut("broca", "opencode2", "oc-synthetic")
                    .moving = moving.then(|| crate::agent_data::journal::Moving {
                    cut: "0123456789abcdef0123456789abcdef".into(),
                    state: crate::agent_data::journal::MovingState::Frozen,
                });
            })
            .unwrap()
    };
    moving(true);
    watching.hint("an agent-data move's hold").await;
    watching.none("an agent-data move's hold");
    assert_ne!(state(&fixture).await, served);
    moving(false);
    watching.hint("the agent-data move's hold cleared").await;
    assert_eq!(state(&fixture).await, served);
    watching.none("nothing else changed");

    // A chat moves for real: by the end the old name answers
    // `session_moved`, and a hint has come for the change that made it so.
    let moving = Fixture::new();
    let mut watching = watch(&moving, &chat).await;
    assert_eq!(
        super::settle(&moving, MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    assert_eq!(
        super::settle(&moving, MOVE_RUN, &forward("s1"))
            .await
            .unwrap()["state"],
        "done"
    );
    let moved = json!({"refused": crate::agent_data::SESSION_MOVED});
    assert_eq!(state(&moving).await, moved);
    watching.hint("the move").await;
}

/// A gate change that concerns another chat costs the watch no read: it is
/// let pass before the read. Counted: two changes for another chat, then
/// one for the watched chat, make exactly one read, the watched chat's.
#[tokio::test]
async fn a_gate_change_for_another_chat_costs_the_watch_no_read() {
    let _serial = SERIAL.lock().await;
    let fixture = cold_chat().await;
    let chat = watched_chat();
    let mut watching = watch(&fixture, &chat).await;
    let journal = fixture.module.journal();
    let reads = wrapup::WATCH_READS.with(std::cell::Cell::get);
    // Another chat's run hold taken and let go: two changes, not this chat's.
    let other = journal
        .hold_for_switch(
            &[("opencode2".to_owned(), "oc-other".to_owned())],
            SwitchKind::Run,
            &destination(),
        )
        .unwrap();
    drop(other);
    // Then the watched chat's own change. The watch takes the changes in
    // order, so once its hint is here the two before it were handled.
    journal
        .gate()
        .hold_retired("oc-synthetic", Retired::Deciding);
    watching.hint("a retire's hold").await;
    assert_eq!(
        wrapup::WATCH_READS.with(std::cell::Cell::get) - reads,
        1,
        "only the watched chat's change was read"
    );
    journal.gate().release_retired("oc-synthetic");
}
