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
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    let moved = fixture.settle(MOVE_RUN, &forward("s1")).await.unwrap();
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
        fixture.settle(MOVE_CHECK, &reverse("s2")).await,
        Ok(
            json!({"state": "done", "ok": true, "messages": 5, "summaries": 1, "hidden_unsummarized": 0})
        )
    );
    let moved = fixture.settle(MOVE_RUN, &reverse("s2")).await.unwrap();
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
        fixture.outcome(MOVE_CHECK, &reverse("s2")).await,
        Ok(
            json!({"state": "done", "ok": false, "hidden_unsummarized": 0, "obstacles": [
                {"code": "summaries_do_not_reach_newest", "count": 4},
            ]})
        )
    );
}

/// A check that did not pass is not remembered: its obstacle (a missing
/// summary) went away, and the repeat under the same switch id checks
/// again and answers what a first call answers now; the run then moves.
#[tokio::test]
async fn closing_1206_a_remembered_check_outlives_the_summary_it_lacked() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    crate::context_db::open_connection(&fixture.path("context.db"), Default::default())
        .unwrap()
        .execute("DELETE FROM compartments", [])
        .unwrap();
    let first = fixture.outcome(MOVE_CHECK, &forward("s1")).await.unwrap();
    assert_eq!(first["ok"], false, "{first}");
    crate::context_db::open_connection(&fixture.path("context.db"), Default::default())
        .unwrap()
        .execute_batch(SUMMARY)
        .unwrap();
    let repeat = fixture.settle(MOVE_CHECK, &forward("s1")).await;
    let fresh = fixture.settle(MOVE_CHECK, &forward("s9")).await;
    assert_eq!(
        repeat, fresh,
        "the repeat answers what a first call answers now"
    );
    assert_eq!(repeat, Ok(ok_check()));
    let moved = fixture.settle(MOVE_RUN, &forward("s1")).await.unwrap();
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
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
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
    let fresh = fixture.outcome(MOVE_CHECK, &forward("s9")).await.unwrap();
    assert_eq!(fresh["ok"], false, "{fresh}");
    let before = fixture.dump();
    let run = fixture.outcome(MOVE_RUN, &forward("s1")).await.unwrap_err();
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
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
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
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    // Dropping `release` (also when an assertion below fails) lets the
    // work's thread go.
    let (release, held) = std::sync::mpsc::channel::<()>();
    *AFTER_ANSWER.lock().unwrap() = Some(Box::new(move || {
        let _ = held.recv();
    }));
    let moved = fixture.outcome(MOVE_RUN, &forward("s1")).await.unwrap();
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
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    let context = fixture.path("context.db");
    *BEFORE_STORE_WORK.lock().unwrap() = Some(Box::new(move || {
        crate::move_in::tests::interleave_after(
            "runner/state_save",
            Box::new(move || {
                crate::context_db::open_connection(&context, Default::default())
                    .unwrap()
                    .execute_batch(
                        "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,created_at)
                         VALUES ('oc-synthetic','opencode2',2,7,7,'oc-late','oc-late','Late','Late',2);",
                    )
                    .unwrap();
            }),
        )
    }));
    let moved = fixture.outcome(MOVE_RUN, &forward("s1")).await.unwrap();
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
        let full = fixture.outcome(MOVE_RUN, &forward("s1")).await;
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
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    assert_eq!(
        fixture.settle(MOVE_RUN, &forward("s1")).await.unwrap()["state"],
        "done"
    );
    let before = fixture.dump();
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s2")).await,
        Ok(
            json!({"state": "done", "ok": true, "messages": 6, "summaries": 0, "hidden_unsummarized": 0})
        )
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
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    interrupt_next_move();
    let crashed = fixture.outcome(MOVE_RUN, &forward("s1")).await.unwrap_err();
    assert_eq!(crashed.code, MOVE_INCOMPLETE, "{crashed:?}");
    fixture.restart();
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s5")).await,
        Ok(
            json!({"state": "done", "ok": true, "messages": 6, "summaries": 0, "hidden_unsummarized": 0})
        )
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
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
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

/// Replace the record at `key` in `context.db` with `edit` applied to it,
/// and give back the text it held.
fn edit_record(fixture: &Fixture, key: &str, edit: impl Fn(&mut Value)) -> String {
    let conn = Connection::open(fixture.path("context.db")).unwrap();
    let text: String = conn
        .query_row(
            "SELECT value FROM schema_migrations_meta WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .unwrap();
    let mut value: Value = serde_json::from_str(&text).unwrap();
    edit(&mut value);
    put_record(fixture, key, &value.to_string());
    text
}

fn put_record(fixture: &Fixture, key: &str, text: &str) {
    Connection::open(fixture.path("context.db"))
        .unwrap()
        .execute(
            "UPDATE schema_migrations_meta SET value = ?2 WHERE key = ?1",
            rusqlite::params![key, text],
        )
        .unwrap();
}

/// The same for the new chat's saved state in `sessions.db`, which holds
/// the move's saved reply.
fn edit_state(fixture: &Fixture, edit: impl Fn(&mut Value)) -> String {
    let conn = Connection::open(fixture.path("sessions.db")).unwrap();
    let text: String = conn
        .query_row(
            "SELECT state FROM sessions WHERE runner = 'thalamus-harness' AND harness = 'claude-code' AND session = 'cc-synthetic'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let mut value: Value = serde_json::from_str(&text).unwrap();
    edit(&mut value);
    put_state(fixture, &value.to_string());
    text
}

fn put_state(fixture: &Fixture, text: &str) {
    Connection::open(fixture.path("sessions.db"))
        .unwrap()
        .execute(
            "UPDATE sessions SET state = ?1 WHERE runner = 'thalamus-harness' AND harness = 'claude-code' AND session = 'cc-synthetic'",
            [text],
        )
        .unwrap();
}

fn imported_list(numbered: bool) -> Vec<u8> {
    let mut list: Value = serde_json::from_str(FORWARD).unwrap();
    list["tag_floor"] = 0.into();
    if numbered {
        list["messages"][0]["numbers"] = json!([{"part": 0, "number": 1}]);
        list["messages"][1]["numbers"] = json!([
            {"part": 0, "number": 2}, {"part": 1, "number": 3}
        ]);
        list["messages"][2]["numbers"] = json!([]); // Tool results receive no number.
        list["messages"][3]["numbers"] = json!([{"part": 0, "number": 4}]);
        list["messages"][4]["numbers"] = json!([
            {"part": 0, "number": 5}, {"part": 1, "number": 6}
        ]);
        list["messages"][7]["numbers"] = json!([
            {"part": 0, "number": 7}, {"part": 1, "number": 8}
        ]);
    }
    serde_json::to_vec(&list).unwrap()
}

fn serve_imported_list(fixture: &Fixture, bytes: Vec<u8>) -> Value {
    let mut call = params("s1", "list-imported", &bytes);
    call["list"]["served_by"] = "destination".into();
    fixture
        .lists
        .lists
        .lock()
        .unwrap()
        .insert("list-imported".into(), bytes);
    call
}

#[tokio::test]
async fn move_run_covers_eight_imported_tags_and_keeps_any_higher_stored_floor() {
    let _serial = SERIAL.lock().await;
    for (stored, expected) in [(0, 8), (12, 12)] {
        let mut fixture = Fixture::new();
        let call = serve_imported_list(&fixture, imported_list(true));
        let conn = Connection::open(fixture.path("context.db")).unwrap();
        assert_eq!(
            crate::move_in::tag_floor(&conn, "opencode2", "oc-synthetic").unwrap(),
            (0, 0)
        );
        if stored != 0 {
            conn.execute(
                "INSERT INTO tags(session_id,harness,message_id,type,tag_number) VALUES ('oc-synthetic','opencode2','oc-1','text',?1)",
                [stored],
            ).unwrap();
        }
        assert_eq!(fixture.settle(MOVE_CHECK, &call).await, Ok(ok_check()));
        let moved = fixture.settle(MOVE_RUN, &call).await.unwrap();
        assert_eq!(
            moved["tag_checkpoint"], expected,
            "source tag floor {stored}"
        );
        fixture.restart();
        fixture.lists.lists.lock().unwrap().remove("list-imported");
        let pages = fixture.pages();
        assert_eq!(fixture.call(MOVE_RUN, &call).await, Ok(moved));
        assert_eq!(
            fixture.pages(),
            pages,
            "a new receipt needs no more list pages"
        );
    }
}

#[tokio::test]
async fn move_run_replays_a_pre_upgrade_zero_checkpoint_from_the_sealed_list() {
    let _serial = SERIAL.lock().await;
    let mut fixture = Fixture::new();
    let call = serve_imported_list(&fixture, imported_list(false));
    assert_eq!(fixture.settle(MOVE_CHECK, &call).await, Ok(ok_check()));
    let mut expected = fixture.settle(MOVE_RUN, &call).await.unwrap();
    assert_eq!(expected["tag_checkpoint"], 0);

    // The old parser ignored numbers altogether. Keeping the original
    // progress and receipt checks that their message checksum still matches.
    let call = serve_imported_list(&fixture, imported_list(true));
    edit_record(
        &fixture,
        &record_key("opencode2", "oc-synthetic"),
        |record| {
            record.as_object_mut().unwrap().remove("list_tag_floor");
            record["list_sha256"] = call["list"]["sha256"].clone();
        },
    );
    fixture.restart();
    expected["tag_checkpoint"] = 8.into();
    let before = fixture.dump();
    let pages = fixture.pages();
    let replay = fixture.call(MOVE_RUN, &call).await.unwrap();
    assert_eq!(result_bytes(&replay), result_bytes(&expected));
    assert_eq!(fixture.pages(), pages + 1);
    assert_eq!(fixture.dump(), before);

    fixture.lists.lists.lock().unwrap().remove("list-imported");
    assert_eq!(
        fixture.call(MOVE_RUN, &call).await.unwrap_err().code,
        list::LIST_GONE
    );
    assert_eq!(fixture.dump(), before);
}

/// One way to change a finished move's records: its name, the records'
/// keys, and the change made to each.
type Case<'a> = (&'static str, Vec<&'a str>, fn(&mut Value));

fn case<'a>(name: &'static str, keys: Vec<&'a str>, edit: fn(&mut Value)) -> Case<'a> {
    (name, keys, edit)
}

/// The store's read of a finished move answers only when every record of
/// the move agrees: each field it compares, changed alone (and, for a field
/// both chats' fences carry, changed in both so their equality still
/// holds), makes it fall back to the full path.
#[tokio::test]
async fn the_stored_read_falls_back_when_any_field_of_a_finished_move_differs() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    forward_done(&fixture).await;
    let params: MoveParams = serde_json::from_value(forward("s1")).unwrap();
    let read = || {
        stored_reply(
            &fixture.path("context.db"),
            &fixture.path("sessions.db"),
            &params,
            None,
        )
        .unwrap()
    };
    assert!(read().is_some(), "the finished move is read from the store");
    let record = record_key("opencode2", "oc-synthetic");
    let source_fence = crate::move_in::fence_key("opencode2", "oc-synthetic");
    let destination_fence = crate::move_in::fence_key("claude-code", "cc-synthetic");
    let progress = crate::move_in::runner_progress_key("opencode2", "oc-synthetic");
    let record = record.as_str();
    let source_fence = source_fence.as_str();
    let destination_fence = destination_fence.as_str();
    let progress = progress.as_str();
    let both = || vec![source_fence, destination_fence];
    let records = [
        case("record: destination", vec![record], |v| {
            v["to"]["session"] = "cc-other".into()
        }),
        case("record: version", vec![record], |v| v["version"] = 2.into()),
        case("record: list checksum", vec![record], |v| {
            v["list_sha256"] = "0".repeat(64).into()
        }),
        case("record: messages checksum", vec![record], |v| {
            v["messages_checksum"] = "other".into()
        }),
        case("new chat's fence", vec![destination_fence], |v| {
            v["extra"] = true.into()
        }),
        case("progress: state", vec![progress], |v| {
            v["state"] = "moving".into()
        }),
        case("progress: target", vec![progress], |v| {
            v["target"]["session"] = "cc-other".into()
        }),
        case("progress: checksum", vec![progress], |v| {
            v["checksum"] = "other".into()
        }),
        case("fences: view version", both(), |v| {
            v["view_version"] = 999_999.into()
        }),
        case("fences: view checksum", both(), |v| {
            v["view_checksum"] = "other".into()
        }),
        case("fences: source harness", both(), |v| {
            v["source_harness"] = "other".into()
        }),
        case("fences: source session", both(), |v| {
            v["source_session"] = "other".into()
        }),
        case("fences: source runner entries", both(), |v| {
            v["source_runner_entries"] = false.into()
        }),
    ];
    for (case, keys, edit) in records {
        let saved: Vec<(&str, String)> = keys
            .iter()
            .map(|key| (*key, edit_record(&fixture, key, edit)))
            .collect();
        assert!(read().is_none(), "{case}: the store's read answered");
        for (key, text) in saved {
            put_record(&fixture, key, &text);
        }
        assert!(read().is_some(), "{case}: not restored");
    }
    let saved = edit_state(&fixture, |state| {
        state["move_reply"]["checksum"] = "other".into()
    });
    assert!(
        read().is_none(),
        "the reply's checksum: the store's read answered"
    );
    put_state(&fixture, &saved);
    assert!(read().is_some(), "the reply's checksum: not restored");
}

/// A retire that lands while a repeat of a finished move reads the saved
/// reply from the store is met before that reply is returned: the repeat
/// answers what a first call answers now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retire_during_the_stored_read_meets_the_saved_reply() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    forward_done(&fixture).await;
    let gate = Arc::clone(fixture.module.journal().gate());
    *DURING_STORED_READ.lock().unwrap() = Some(Box::new(move || {
        gate.hold_retired("cc-synthetic", Retired::Deleted);
    }));
    let repeat = fixture.call(MOVE_RUN, &forward("s1")).await;
    assert!(DURING_STORED_READ.lock().unwrap().is_none(), "the hook ran");
    let fresh = fixture.call(MOVE_RUN, &forward("s9")).await;
    assert_eq!(
        repeat, fresh,
        "the repeat answers what a first call answers now"
    );
    assert_eq!(repeat.unwrap_err().code, SESSION_RETIRED);
}

/// A `move.run` whose store read awaited while an identical call started
/// the work, and a retire began deciding about the chat: the call is met by
/// the gate before it attaches to that work, as a first call is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retire_during_a_runs_store_read_meets_the_work_it_would_attach_to() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    // The second call stops in its store read until `go` sends (or is
    // dropped, when an assertion fails).
    let (arrived, in_read) = tokio::sync::oneshot::channel();
    let (go, wait) = std::sync::mpsc::channel::<()>();
    *DURING_STORED_READ.lock().unwrap() = Some(Box::new(move || {
        let _ = arrived.send(());
        let _ = wait.recv();
    }));
    let module = fixture.module.clone();
    let encoded = wire::encode(MOVE_RUN, &forward("s1"));
    let second = tokio::spawn(async move { handle(&module, &encoded).await });
    in_read.await.unwrap();
    // The identical first call starts the work, which stops holding both
    // chats.
    let (release, reached) = stop_store_work();
    let module = fixture.module.clone();
    let first =
        tokio::spawn(async move { outcome_module(&module, MOVE_RUN, &forward("s1")).await });
    reached.await.unwrap();
    fixture
        .gate()
        .hold_retired("oc-synthetic", Retired::Deciding);
    go.send(()).unwrap();
    let second = second.await.unwrap();
    let fresh = fixture.call(MOVE_RUN, &forward("s9")).await;
    fixture.gate().release_retired("oc-synthetic");
    release.send(()).unwrap();
    first.await.unwrap().ok();
    assert_eq!(
        second, fresh,
        "the call answers what a first call answers now"
    );
    let refusal = second.unwrap_err();
    assert_eq!(refusal.code, CHAT_HELD, "{refusal:?}");
    assert_eq!(refusal.detail, Some(json!({"cause": "retire_deciding"})));
}
