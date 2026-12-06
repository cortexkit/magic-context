//! Regression tests from the closing look at the service's memory (its
//! probes, committed with their names kept): a chat that was moved into can
//! be moved on; only a passed check is remembered; the gate is asked last,
//! in memory, just before the memory may answer; a finished move is let go
//! before its answer is handed out; holds carry the chat's two names; and
//! what a caller sees for a late-source move and for a check of a chat in
//! each move state.

use super::*;
use crate::agent_data::gate::Retired;

/// The mover's own fixture for a chain of moves: the new chat of the
/// forward move, moved back to OpenCode 2 under a new name.
const REVERSE: &str = include_str!("../../testdata/harness-change-move/reverse.json");

const SUMMARY: &str = "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,created_at)
     VALUES ('oc-synthetic','opencode2',1,1,6,'oc-1','oc-6','Summary','Content',1);";

/// The second hop's request, as `reverse.json` lists it.
pub(super) fn reverse(switch_id: &str) -> Value {
    json!({
        "switch_id": switch_id,
        "source": {"harness": "claude-code", "session": "cc-synthetic", "runner": "thalamus-harness"},
        "destination": {"harness": "opencode2", "session": "oc-return-synthetic", "runner": "thalamus-harness"},
        "list": {
            "id": "list-reverse",
            "bytes": REVERSE.len(),
            "sha256": format!("{:x}", Sha256::digest(REVERSE.as_bytes())),
            "messages": 5,
            "served_by": "source",
        },
    })
}

/// The forward move, finished through the service, and the runner holding
/// the second hop's list.
pub(super) async fn forward_done(fixture: &Fixture) {
    assert_eq!(
        fixture.call(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    let moved = fixture.call(MOVE_RUN, &forward("s1")).await.unwrap();
    assert_eq!(moved["state"], "done", "{moved}");
    fixture
        .lists
        .lists
        .lock()
        .unwrap()
        .insert("list-reverse".into(), REVERSE.as_bytes().to_vec());
}

/// Right after the first move, before the new chat ran: the second hop is
/// checked and moved, as the mover itself takes it.
#[tokio::test]
async fn closing_1206_a_chat_moved_into_can_be_moved_on() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    forward_done(&fixture).await;
    assert_eq!(
        fixture.call(MOVE_CHECK, &reverse("s2")).await,
        Ok(json!({"state": "done", "ok": true, "messages": 5, "summaries": 1}))
    );
    let moved = fixture.call(MOVE_RUN, &reverse("s2")).await.unwrap();
    assert_eq!(moved["state"], "done", "{moved}");
    assert_eq!(moved["tag_checkpoint"], 43, "{moved}");
}

/// After the new chat ran once: the second hop's check names the real
/// obstacle (the new chat's own messages have no summary yet), not an
/// outgoing move of the chat that was moved into.
#[tokio::test]
async fn closing_1206_a_chat_moved_into_that_ran_can_be_moved_on() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    forward_done(&fixture).await;
    fixture
        .module
        .setup(route(destination()), setup_request())
        .unwrap();
    fixture.module.idle(&destination()).await.unwrap();
    assert_eq!(
        fixture.call(MOVE_CHECK, &reverse("s2")).await,
        Ok(json!({"state": "done", "ok": false, "obstacles": [
            {"code": "summaries_do_not_reach_newest", "count": 4},
        ]}))
    );
}

/// A check that did not pass is not remembered: its obstacle (a missing
/// summary) went away, and the repeat under the same switch id checks
/// again and answers what a first call answers now; the run then moves.
#[tokio::test]
async fn closing_1206_a_remembered_check_outlives_the_summary_it_lacked() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    Connection::open(fixture.path("context.db"))
        .unwrap()
        .execute("DELETE FROM compartments", [])
        .unwrap();
    let first = fixture.call(MOVE_CHECK, &forward("s1")).await.unwrap();
    assert_eq!(first["ok"], false, "{first}");
    Connection::open(fixture.path("context.db"))
        .unwrap()
        .execute_batch(SUMMARY)
        .unwrap();
    let repeat = fixture.call(MOVE_CHECK, &forward("s1")).await;
    let fresh = fixture.call(MOVE_CHECK, &forward("s9")).await;
    assert_eq!(
        repeat, fresh,
        "the repeat answers what a first call answers now"
    );
    assert_eq!(repeat, Ok(ok_check()));
    let moved = fixture.call(MOVE_RUN, &forward("s1")).await.unwrap();
    assert_eq!(moved["state"], "done", "{moved}");
}

/// A passed check is remembered: it is a replay of the pass, not a promise.
/// The new chat got state of its own after the pass; the repeat replays
/// `ok: true`, and `move.run`, which asks everything again itself, refuses
/// the occupied chat and writes nothing.
#[tokio::test]
async fn closing_1206_a_remembered_check_outlives_an_occupied_destination() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    assert_eq!(
        fixture.call(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    fixture
        .module
        .setup(route(destination()), setup_request())
        .unwrap();
    fixture.module.idle(&destination()).await.unwrap();
    assert_eq!(
        fixture.call(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    let fresh = fixture.call(MOVE_CHECK, &forward("s9")).await.unwrap();
    assert_eq!(fresh["ok"], false, "{fresh}");
    let before = fixture.dump();
    let run = settle(&fixture, MOVE_RUN, &forward("s1"))
        .await
        .unwrap_err();
    assert_eq!(run.code, "target_exists", "{run:?}");
    assert_eq!(fixture.dump(), before, "the refused run wrote");
}

/// A retire that lands after the call's retire question, while its store
/// reads run, is met by the gate's last look before the memory answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_1206_a_retire_after_the_retire_look_meets_the_memory() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    assert_eq!(
        fixture.call(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    let gate = Arc::clone(fixture.module.journal().gate());
    *AFTER_RETIRE_LOOK.lock().unwrap() = Some(Box::new(move || {
        gate.hold_retired("oc-synthetic", Retired::Deleted);
    }));
    let repeat = fixture.call(MOVE_CHECK, &forward("s1")).await;
    assert!(AFTER_RETIRE_LOOK.lock().unwrap().is_none(), "the hook ran");
    let fresh = fixture.call(MOVE_CHECK, &forward("s9")).await;
    let run = fixture.call(MOVE_RUN, &forward("s1")).await;
    assert_eq!(
        repeat, fresh,
        "the repeat answers what a first call answers now"
    );
    assert_eq!(repeat.unwrap_err().code, SESSION_RETIRED);
    assert_eq!(
        run.unwrap_err().code,
        SESSION_RETIRED,
        "a later step refuses too"
    );
}

/// A finished move is let go before its answer is handed out: with the
/// work's thread held right after it handed the answer out, the move is no
/// longer remembered at the instant its caller has the answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_1206_the_tables_yields_do_not_wait_for_the_entry_to_go() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    assert_eq!(
        fixture.call(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    // Dropping `release` (also when an assertion below fails) lets the
    // work's thread go.
    let (release, held) = std::sync::mpsc::channel::<()>();
    *AFTER_ANSWER.lock().unwrap() = Some(Box::new(move || {
        let _ = held.recv();
    }));
    let moved = fixture.call(MOVE_RUN, &forward("s1")).await.unwrap();
    assert_eq!(moved["state"], "done", "{moved}");
    assert!(
        !fixture.module.harness_switch().remembers(MOVE_RUN),
        "a finished move is still remembered when its caller has the answer"
    );
    drop(release);
}

/// A switch hold on a chat whose harness holds the fence key's separator:
/// its taking, its upgrade and its release are told for that chat, and a
/// retire's look for the chat id sees the hold.
#[tokio::test]
async fn closing_1206_a_hold_on_a_harness_with_a_colon_is_told_for_another_chat() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    let mut changes = fixture.gate().subscribe_changes();
    let names = [("a:b".to_owned(), "c".to_owned())];
    let guard = fixture
        .module
        .journal()
        .hold_for_switch(&names, SwitchKind::Check, &destination())
        .unwrap();
    // The gate tells a change synchronously, before the call returns.
    let taken = changes.try_recv().unwrap();
    let seen_by_retire = fixture.gate().switch_holds_chat_id("c");
    fixture.module.journal().upgrade_switch(&guard);
    let upgraded = changes.try_recv().unwrap();
    drop(guard);
    let released = changes.try_recv().unwrap();
    assert!(taken.concerns("a:b", "c"), "{taken:?}");
    assert!(
        seen_by_retire,
        "a retire of chat id c does not see the switch's hold"
    );
    assert!(upgraded.concerns("a:b", "c"), "{upgraded:?}");
    assert!(released.concerns("a:b", "c"), "{released:?}");
    assert!(!upgraded.concerns("a", "b:c"), "{upgraded:?}");
    assert!(!released.concerns("a", "b:c"), "{released:?}");
}

/// Rows written to the old chat while it moved (`late_source`): the stored
/// answer keeps `source_advanced: true` and agrees with the full path byte
/// for byte, in process and after a restart, and neither reads a page or
/// writes.
#[tokio::test]
async fn closing_1206_a_late_source_move_answers_as_the_full_path() {
    let _serial = SERIAL.lock().await;
    let mut fixture = Fixture::new();
    assert_eq!(
        fixture.call(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    let context = fixture.path("context.db");
    *BEFORE_STORE_WORK.lock().unwrap() = Some(Box::new(move || {
        crate::move_in::tests::interleave_after(
            "runner/state_save",
            Box::new(move || {
                Connection::open(&context)
                    .unwrap()
                    .execute_batch(
                        "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,created_at)
                         VALUES ('oc-synthetic','opencode2',2,7,7,'oc-late','oc-late','Late','Late',2);",
                    )
                    .unwrap();
            }),
        )
    }));
    let moved = fixture.call(MOVE_RUN, &forward("s1")).await.unwrap();
    assert_eq!(moved["source_advanced"], true, "{moved}");
    for restarted in [false, true] {
        if restarted {
            fixture.restart();
        }
        let before = fixture.dump();
        let pages = fixture.pages();
        let stored = fixture.call(MOVE_RUN, &forward("s1")).await.unwrap();
        assert_eq!(
            fixture.pages(),
            pages,
            "restarted={restarted}: a page was read"
        );
        NO_STORED_ANSWER.store(true, Ordering::SeqCst);
        let full = fixture.call(MOVE_RUN, &forward("s1")).await;
        NO_STORED_ANSWER.store(false, Ordering::SeqCst);
        assert_eq!(
            result_bytes(&stored),
            result_bytes(&moved),
            "restarted={restarted}"
        );
        assert_eq!(
            result_bytes(&full.unwrap()),
            result_bytes(&moved),
            "restarted={restarted}"
        );
        assert_eq!(fixture.dump(), before, "restarted={restarted}");
    }
}

/// What `move.check` answers for an old chat in each move state. A check of
/// a finished move whose new chat has not run answers a check (`ok: true`,
/// no summaries left under the old name), never the move's own reply.
#[tokio::test]
async fn closing_1206_what_a_check_answers_in_each_move_state() {
    let _serial = SERIAL.lock().await;
    // Finished, the new chat has not run.
    let fixture = Fixture::new();
    assert_eq!(
        fixture.call(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    assert_eq!(
        fixture.call(MOVE_RUN, &forward("s1")).await.unwrap()["state"],
        "done"
    );
    let before = fixture.dump();
    assert_eq!(
        fixture.call(MOVE_CHECK, &forward("s2")).await,
        Ok(json!({"state": "done", "ok": true, "messages": 6, "summaries": 0}))
    );
    // The new chat ran: the old chat moved, and its move's reply is gone.
    fixture
        .module
        .setup(route(destination()), setup_request())
        .unwrap();
    fixture.module.idle(&destination()).await.unwrap();
    let ran = fixture.dump();
    let refusal = fixture.call(MOVE_CHECK, &forward("s4")).await.unwrap_err();
    assert_eq!(refusal.code, "session_already_moved", "{refusal:?}");
    assert_eq!(fixture.dump(), ran);
    let _ = before;
    // Interrupted after the state save (the old chat is `moving`), restarted.
    let mut fixture = Fixture::new();
    assert_eq!(
        fixture.call(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    interrupt_next_move();
    let crashed = fixture.call(MOVE_RUN, &forward("s1")).await.unwrap_err();
    assert_eq!(crashed.code, MOVE_INCOMPLETE, "{crashed:?}");
    fixture.restart();
    assert_eq!(
        fixture.call(MOVE_CHECK, &forward("s5")).await,
        Ok(json!({"state": "done", "ok": true, "messages": 6, "summaries": 0}))
    );
}

/// A chat an agent-data cut released to another computer: `move.check` and
/// `move.run` answer the gate's own word for it (`session_moved`), fresh
/// and against a remembered passed check, before any hold, list page or
/// write.
#[tokio::test]
async fn a_chat_released_to_another_computer_answers_the_gates_word() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    assert_eq!(
        fixture.call(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    fixture
        .module
        .journal()
        .change(|contents| {
            contents
                .session_mut("thalamus", "opencode2", "oc-synthetic")
                .released = Some(crate::agent_data::journal::Released {
                cut: "cut-1".into(),
                holder: "author".into(),
                holder_box: Some("box-2".into()),
                archive: None,
            });
        })
        .unwrap();
    let gate_word = fixture
        .gate()
        .check(&source())
        .expect_err("the gate refuses a released chat")
        .refusal();
    let before = fixture.dump();
    let pages = fixture.pages();
    let repeat = fixture.call(MOVE_CHECK, &forward("s1")).await;
    let fresh = fixture.call(MOVE_CHECK, &forward("s9")).await;
    let run = fixture.call(MOVE_RUN, &forward("s1")).await;
    assert_eq!(
        repeat, fresh,
        "the repeat answers what a first call answers now"
    );
    assert_eq!(repeat, Err(gate_word.clone()));
    assert_eq!(run, Err(gate_word));
    assert_eq!(fixture.pages(), pages, "a list page was read");
    assert_eq!(fixture.dump(), before, "something was written");
}
