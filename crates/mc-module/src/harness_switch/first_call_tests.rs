//! The service's memory never answers what the store and the gates would
//! refuse a first call. Every operation asks a first call's questions
//! (`first_call_questions`) before a remembered answer or work in flight
//! can answer it; a finished move is remembered only by the store, which
//! answers its repeat without the list.

use super::closing_look_tests::{forward_done, reverse};
use super::wrapup_service_tests::{cold_chat, settle_wrapup, wrapup_params};
use super::*;
use crate::agent_data::gate::Retired;

/// Which move of a chain the move operations are asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hop {
    /// The old chat's first move (`forward.json`).
    First,
    /// After the first move finished, the chat it moved into moved on (back
    /// to OpenCode 2 under a new name, `reverse.json`): a move back is the
    /// normal case, and its old chat carries the first move's record.
    Second,
}

impl Hop {
    /// The old and the new chat's session ids.
    fn sessions(self) -> (&'static str, &'static str) {
        match self {
            Hop::First => ("oc-synthetic", "cc-synthetic"),
            Hop::Second => ("cc-synthetic", "oc-return-synthetic"),
        }
    }

    fn destination(self) -> SessionRef {
        match self {
            Hop::First => destination(),
            Hop::Second => SessionRef::new("thalamus-harness", "opencode2", "oc-return-synthetic"),
        }
    }

    /// The move request of this hop under `switch_id`.
    fn request(self, switch_id: &str) -> Value {
        match self {
            Hop::First => forward(switch_id),
            Hop::Second => reverse(switch_id),
        }
    }
}

/// What the service remembers for a request when the event happens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Memory {
    /// The request finished with an answer.
    Answer,
    /// The request's work is still running; an identical call attaches.
    InFlight,
}

/// What happens to the chats between the first call and its repeat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    /// A retire of the old chat's agent closed it (while it decides, for
    /// work in flight: a retire cannot close a chat a switch holds).
    RetireSource,
    /// The same for the new chat.
    RetireDestination,
    /// The chat moved and its new chat ran since, so the move's saved
    /// reply is gone.
    DestinationAdvanced,
    /// Another operation of this module holds the chats (here a hold taken
    /// as another switch's check takes it).
    HeldByAnother,
}

/// What the repeat must answer, or why the pair cannot happen.
enum Expect {
    /// Refused with this code, exactly as a first call is refused now.
    Refused(&'static str),
    CannotHappen(&'static str),
}

/// The table: every operation of the service, every kind of memory, every
/// event. An operation added to [`OPS`] without a row here fails the test.
fn expected(op: &str, memory: Memory, event: Event) -> Expect {
    use Event::*;
    use Expect::*;
    use Memory::*;
    match (op, memory, event) {
        (MOVE_CHECK | MOVE_RUN, Answer, RetireSource | RetireDestination) => {
            Refused(SESSION_RETIRED)
        }
        (MOVE_CHECK | MOVE_RUN, Answer, DestinationAdvanced) => {
            Refused("session_already_moved")
        }
        (MOVE_CHECK | MOVE_RUN, InFlight, RetireSource | RetireDestination) => {
            Refused(CHAT_HELD)
        }
        (MOVE_CHECK | MOVE_RUN, InFlight, DestinationAdvanced) => CannotHappen(
            "the work holds both chats, so no move of them can finish while it runs",
        ),
        (WRAPUP_START, Answer, RetireSource) => Refused(SESSION_RETIRED),
        (WRAPUP_START, InFlight, RetireSource) => Refused(CHAT_HELD),
        (WRAPUP_START, _, RetireDestination) => {
            CannotHappen("wrapup.start names one chat, the old one")
        }
        // The chat's own move is the gate's word for it.
        (WRAPUP_START, Answer, DestinationAdvanced) => {
            Refused(crate::agent_data::SESSION_MOVED)
        }
        (WRAPUP_START, InFlight, DestinationAdvanced) => CannotHappen(
            "a move of the chat waits for the wrap-up's work in the chat's worker",
        ),
        (MOVE_CHECK | MOVE_RUN | WRAPUP_START, Answer, HeldByAnother) => Refused(CHAT_HELD),
        (WRAPUP_START, InFlight, HeldByAnother) => Refused(CHAT_HELD),
        (MOVE_CHECK | MOVE_RUN, InFlight, HeldByAnother) => CannotHappen(
            "the work holds both chats, so no other operation can hold them while it runs",
        ),
        (other, _, _) => panic!(
            "{other} has no row: a new operation must ask first_call_questions before its memory answers, and be added here"
        ),
    }
}

/// Every operation of the service, every remembered-answer kind, against a
/// retire of either chat and a destination that advanced: the repeat gets
/// what a first call gets now, never the remembered answer. The move
/// operations are walked for a chat's first move and for the second hop of
/// a chain.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_operation_asks_a_first_calls_questions_before_its_memory_answers() {
    let _serial = SERIAL.lock().await;
    let mut walked = Vec::new();
    let mut cannot = Vec::new();
    for op in OPS {
        match op {
            MOVE_CHECK | MOVE_RUN | WRAPUP_START => {}
            // These remember nothing: each call reads afresh through the
            // gate, as a first call does.
            SUMMARIZER_READ | SUMMARIZER_WATCH | SUMMARIZER_UNWATCH => continue,
            other => panic!(
                "{other} is not walked: a new operation must ask first_call_questions before its memory answers, and be added here"
            ),
        }
        let hops: &[Hop] = if op == WRAPUP_START {
            &[Hop::First]
        } else {
            &[Hop::First, Hop::Second]
        };
        for (&hop, memory) in hops
            .iter()
            .flat_map(|hop| [(hop, Memory::Answer), (hop, Memory::InFlight)])
        {
            for event in [
                Event::RetireSource,
                Event::RetireDestination,
                Event::DestinationAdvanced,
                Event::HeldByAnother,
            ] {
                match expected(op, memory, event) {
                    Expect::CannotHappen(why) => cannot.push((op, hop, memory, event, why)),
                    Expect::Refused(code) => {
                        let (repeat, first) = walk(op, memory, event, hop).await;
                        let case = format!("{op} {hop:?} {memory:?} {event:?}");
                        assert_eq!(repeat.code, code, "{case}: {repeat:?}");
                        // Memory answers nothing a first call would not.
                        assert_eq!(repeat, first, "{case}");
                        match (memory, event) {
                            (_, Event::HeldByAnother) => assert_eq!(repeat.detail, None, "{case}"),
                            (Memory::InFlight, _) => assert_eq!(
                                repeat.detail,
                                Some(json!({"cause": "retire_deciding"})),
                                "{case}"
                            ),
                            (_, Event::DestinationAdvanced) if op != WRAPUP_START => assert_eq!(
                                repeat.detail,
                                Some(json!({"moved_to": hop.destination()})),
                                "{case}"
                            ),
                            _ => {}
                        }
                        walked.push((op, hop, memory, event));
                    }
                }
            }
        }
    }
    // 17 and 7 for the first move; the second hop adds the move
    // operations' 12 walked pairs and 4 that cannot happen.
    assert_eq!(walked.len(), 29, "{walked:?}");
    assert_eq!(cannot.len(), 11, "{cannot:?}");
}

/// The repeat of `op` for `hop` after `memory` was made and `event`
/// happened, and what a first call of `op` (another switch id, nothing
/// remembered) gets at that moment.
async fn walk(op: &str, memory: Memory, event: Event, hop: Hop) -> (Refusal, Refusal) {
    let fixture = if op == WRAPUP_START {
        cold_chat().await
    } else {
        Fixture::new()
    };
    if hop == Hop::Second {
        forward_done(&fixture).await;
    }
    let params = if op == WRAPUP_START {
        wrapup_params("w1")
    } else {
        hop.request("h1")
    };
    if op == MOVE_RUN {
        let checked = fixture.call(MOVE_CHECK, &params).await.unwrap();
        assert_eq!(checked["ok"], true, "{checked}");
    }
    let (source_session, destination_session) = hop.sessions();
    let session = match event {
        Event::RetireDestination => destination_session,
        _ => source_session,
    };
    match memory {
        Memory::Answer => {
            let answer = if op == WRAPUP_START {
                settle_wrapup(&fixture, "w1").await.unwrap()
            } else {
                fixture.call(op, &params).await.unwrap()
            };
            assert_ne!(answer, running(), "{op}");
            // A finished move is not remembered; a check and a wrap-up are.
            // The work settles its entry before it hands out its answer, so
            // this holds at the instant the answer is here.
            let switch = fixture.module.harness_switch();
            assert_eq!(switch.remembers(op), op != MOVE_RUN, "{op}");
            let mut _held = None;
            match event {
                Event::RetireSource | Event::RetireDestination => {
                    fixture.gate().hold_retired(session, Retired::Deleted);
                }
                Event::HeldByAnother => _held = Some(hold_both(&fixture, hop)),
                Event::DestinationAdvanced if op == WRAPUP_START => {
                    // The chat moved away and is served elsewhere now.
                    fixture
                        .module
                        .journal()
                        .change(|contents| {
                            contents
                                .session_mut("thalamus", "opencode2", "oc-synthetic")
                                .released = Some(crate::agent_data::journal::Released {
                                cut: "cut-1".into(),
                                holder: "author".into(),
                                holder_box: None,
                                archive: None,
                            });
                        })
                        .unwrap();
                }
                Event::DestinationAdvanced => {
                    if op == MOVE_CHECK {
                        assert_eq!(
                            fixture.call(MOVE_RUN, &params).await.unwrap()["state"],
                            "done"
                        );
                    }
                    fixture
                        .module
                        .setup(route(hop.destination()), setup_request())
                        .unwrap();
                    fixture.module.idle(&hop.destination()).await.unwrap();
                }
            }
            let repeat = fixture.call(op, &params).await.unwrap_err();
            let first = fixture.call(op, &first_call(op, hop)).await.unwrap_err();
            (repeat, first)
        }
        Memory::InFlight => {
            let module = fixture.module.clone();
            let encoded = wire::encode(op, &params);
            let (release, first) = if op == WRAPUP_START {
                fixture.lists.reads_open.send_replace(false);
                let first = tokio::spawn(async move { handle(&module, &encoded).await });
                while !fixture.module.harness_switch().remembers(op) {
                    tokio::task::yield_now().await;
                }
                (None, first)
            } else {
                let (release, reached) = stop_store_work();
                let first = tokio::spawn(async move { handle(&module, &encoded).await });
                reached.await.unwrap();
                (Some(release), first)
            };
            let held = if event == Event::HeldByAnother {
                Some(hold_both(&fixture, hop))
            } else {
                fixture.gate().hold_retired(session, Retired::Deciding);
                None
            };
            let refusal = fixture.call(op, &params).await.unwrap_err();
            let first_refusal = fixture.call(op, &first_call(op, hop)).await.unwrap_err();
            // The retire or the other hold leaves the chat; the work goes on
            // to its own end.
            drop(held);
            fixture.gate().release_retired(session);
            match release {
                Some(release) => release.send(()).unwrap(),
                None => {
                    fixture.lists.reads_open.send_replace(true);
                }
            }
            first.await.unwrap().ok();
            (refusal, first_refusal)
        }
    }
}

/// A hold of both chats of `hop` by another operation, as another switch's
/// check takes it.
fn hold_both(fixture: &Fixture, hop: Hop) -> crate::agent_data::gate::SwitchHoldGuard {
    let params: MoveParams = serde_json::from_value(hop.request("held")).unwrap();
    fixture
        .module
        .journal()
        .hold_for_switch(&params.names(), SwitchKind::Check, &hop.destination())
        .expect("nothing else holds the chats")
}

/// The same request as the walk's, under a switch id nothing remembers.
fn first_call(op: &str, hop: Hop) -> Value {
    if op == WRAPUP_START {
        wrapup_params("w9")
    } else {
        hop.request("h9")
    }
}

/// Resets [`NO_STORED_ANSWER`] however the test ends.
struct FullPathOnly;

impl FullPathOnly {
    fn on() -> Self {
        NO_STORED_ANSWER.store(true, Ordering::SeqCst);
        Self
    }
}

impl Drop for FullPathOnly {
    fn drop(&mut self) {
        NO_STORED_ANSWER.store(false, Ordering::SeqCst);
    }
}

/// Which way a repeat of a finished move went.
#[derive(Debug, PartialEq, Eq)]
enum Way {
    /// The store's saved reply, no list read.
    Stored,
    /// A first call's question refused it, nothing read.
    Refused,
    /// The store read did not match; the full path answered.
    FullPath,
}

/// The repeat `params` of a finished move, answered once with the store's
/// read allowed and once by the full path alone: the two answers are
/// equal, neither call writes, and the first went `way`.
async fn compare(
    fixture: &Fixture,
    params: &Value,
    way: Way,
    state: &str,
) -> Result<Value, Refusal> {
    let before = fixture.dump();
    let pages = fixture.pages();
    let stored = settle(fixture, MOVE_RUN, params).await;
    let read = fixture.pages() - pages;
    let went = match (&stored, read) {
        (Ok(_), 0) => Way::Stored,
        (Err(_), 0) => Way::Refused,
        (_, _) => Way::FullPath,
    };
    assert_eq!(went, way, "{state}: {stored:?}");
    assert_eq!(fixture.dump(), before, "{state}: the repeat wrote");
    let full = {
        let _full = FullPathOnly::on();
        settle(fixture, MOVE_RUN, params).await
    };
    assert_eq!(fixture.dump(), before, "{state}: the full path wrote");
    match (&stored, &full) {
        (Ok(stored), Ok(full)) => assert_eq!(result_bytes(stored), result_bytes(full), "{state}"),
        _ => assert_eq!(stored, full, "{state}"),
    }
    stored
}

/// A finished move, through the service.
async fn finished(fixture: &Fixture) -> Value {
    assert_eq!(
        fixture.call(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    let moved = fixture.call(MOVE_RUN, &forward("s1")).await.unwrap();
    assert_eq!(moved["state"], "done", "{moved}");
    moved
}

/// Every finished-move store state the fixtures make: the store's read
/// answers exactly what the full path answers for the same request, or
/// leaves the answer to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_stored_answer_of_a_finished_move_is_what_the_full_path_answers() {
    let _serial = SERIAL.lock().await;

    // Finished, in this process and after a restart.
    let mut fixture = Fixture::new();
    let moved = finished(&fixture).await;
    let again = compare(&fixture, &forward("s1"), Way::Stored, "finished").await;
    assert_eq!(result_bytes(&again.unwrap()), result_bytes(&moved));
    fixture.restart();
    compare(&fixture, &forward("s1"), Way::Stored, "finished, restarted")
        .await
        .unwrap();

    // The second hop of a chain (the chat moved into, moved on), finished,
    // in this process and after a restart.
    let mut fixture = Fixture::new();
    forward_done(&fixture).await;
    let checked = fixture.call(MOVE_CHECK, &reverse("h1")).await.unwrap();
    assert_eq!(checked["ok"], true, "{checked}");
    let moved = fixture.call(MOVE_RUN, &reverse("h1")).await.unwrap();
    assert_eq!(moved["state"], "done", "{moved}");
    let again = compare(&fixture, &reverse("h1"), Way::Stored, "second hop").await;
    assert_eq!(result_bytes(&again.unwrap()), result_bytes(&moved));
    fixture.restart();
    compare(
        &fixture,
        &reverse("h1"),
        Way::Stored,
        "second hop, restarted",
    )
    .await
    .unwrap();

    // Finished, and the new chat's first save dropped the reply.
    let fixture = Fixture::new();
    finished(&fixture).await;
    fixture
        .module
        .setup(route(destination()), setup_request())
        .unwrap();
    fixture.module.idle(&destination()).await.unwrap();
    let refusal = compare(&fixture, &forward("s1"), Way::Refused, "advanced")
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "session_already_moved");

    // Finished, then either chat closed by a retire.
    for session in ["oc-synthetic", "cc-synthetic"] {
        let fixture = Fixture::new();
        finished(&fixture).await;
        fixture.gate().hold_retired(session, Retired::Deleted);
        let refusal = compare(&fixture, &forward("s1"), Way::Refused, session)
            .await
            .unwrap_err();
        assert_eq!(refusal.code, SESSION_RETIRED, "{session}");
    }

    // A crash right after the mover's last write, then a restart.
    let mut fixture = Fixture::new();
    assert_eq!(
        fixture.call(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    *BEFORE_STORE_WORK.lock().unwrap() = Some(Box::new(|| {
        crate::move_in::tests::crash_after_phase("fence")
    }));
    assert!(fixture.call(MOVE_RUN, &forward("s1")).await.is_err());
    fixture.restart();
    compare(
        &fixture,
        &forward("s1"),
        Way::Stored,
        "crash after the last write",
    )
    .await
    .unwrap();

    // A different list for the same two chats.
    let fixture = Fixture::new();
    finished(&fixture).await;
    let other = changed_list("tag_floor");
    fixture
        .lists
        .lists
        .lock()
        .unwrap()
        .insert("list-other".into(), other.clone());
    let refusal = compare(
        &fixture,
        &params("s2", "list-other", &other),
        Way::Refused,
        "another list",
    )
    .await
    .unwrap_err();
    assert_eq!(refusal.code, REQUEST_CONFLICT);

    // A record written before it held the messages' checksum.
    let fixture = Fixture::new();
    finished(&fixture).await;
    write_service_record(
        &fixture,
        json!(destination_chat()),
        forward("s1")["list"]["sha256"].as_str().unwrap(),
    );
    compare(
        &fixture,
        &forward("s1"),
        Way::FullPath,
        "a record without the checksum",
    )
    .await
    .unwrap();

    // A crash between the service's record and the mover's first write,
    // then the operator moved the chats by hand with a list whose messages
    // differ: the record names a list the mover never moved.
    let fixture = Fixture::new();
    hand_move(&fixture);
    let mut named: Value = serde_json::from_str(FORWARD).unwrap();
    named["messages"][0]["mid"] = "cc-other".into();
    let named = serde_json::to_vec(&named).unwrap();
    let request: crate::move_in::MoveRequest = serde_json::from_slice(&named).unwrap();
    Connection::open(fixture.path("context.db"))
        .unwrap()
        .execute(
            "INSERT OR REPLACE INTO schema_migrations_meta (key, value) VALUES (?1, ?2)",
            rusqlite::params![
                record_key("opencode2", "oc-synthetic"),
                json!({
                    "version": 1,
                    "to": destination_chat(),
                    "list_sha256": format!("{:x}", Sha256::digest(&named)),
                    "messages_checksum": crate::move_renumber::Numbering::runner_checksum(
                        request.messages.as_deref().unwrap()
                    ),
                })
                .to_string(),
            ],
        )
        .unwrap();
    fixture
        .lists
        .lists
        .lock()
        .unwrap()
        .insert("list-named".into(), named.clone());
    let refusal = compare(
        &fixture,
        &params("s1", "list-named", &named),
        Way::FullPath,
        "a hand move of another list",
    )
    .await
    .unwrap_err();
    assert_eq!(refusal.code, "session_already_moved", "{refusal:?}");
}

/// The operator's move of the forward list, as `ck-mc move-in` makes it.
fn hand_move(fixture: &Fixture) {
    let request: crate::move_in::MoveRequest = serde_json::from_str(FORWARD).unwrap();
    let db = crate::context_db::ContextDb::open_for_move(&fixture.path("context.db")).unwrap();
    let store = crate::store::Store::open_for_move(&fixture.path("sessions.db")).unwrap();
    crate::move_in::move_in(db, &store, &fixture.module.settings(), &request).unwrap();
}
