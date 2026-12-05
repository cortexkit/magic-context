//! A chat is never both held by a harness switch and closed by a retire of
//! its agent, whichever comes first. A switch's hold (a check's or a move's)
//! counts for a retire as a move that holds the chat: the retire decides
//! nothing that round. A chat a retire holds or closed is refused by every
//! switch operation before any hold is taken or anything written: closed
//! (being deleted, deleted, or its delete parked) as `session_retired`, the
//! word the operator's `ck-mc move-in` gets; while a retire decides, as
//! `chat_held` with cause `retire_deciding`, which ends within its round.

use super::*;
use crate::agent_data::gate::Retired;
use crate::retire::Host as _;

const AGENT: &str = "agent-retired-switch";

fn wrapup_params(switch_id: &str) -> Value {
    json!({
        "switch_id": switch_id,
        "chat": {"harness": "opencode2", "session": "oc-synthetic", "runner": "thalamus"},
    })
}

fn names() -> Vec<(String, String)> {
    vec![
        ("opencode2".to_owned(), "oc-synthetic".to_owned()),
        ("claude-code".to_owned(), "cc-synthetic".to_owned()),
    ]
}

/// What the retire decided for chat id `session`, if anything.
fn decided(fixture: &Fixture, session: &str) -> Option<String> {
    crate::retire::rows::decided(
        &Connection::open(fixture.path("context.db")).unwrap(),
        session,
    )
    .unwrap()
    .map(|(state, _)| state)
}

/// A check and a move that hold the chats first: a retire of either chat
/// id leaves it alone that round (`Later`), decides and deletes nothing,
/// and the operation then finishes as it would have.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switch_holding_the_chats_first_keeps_a_retire_from_them_that_round() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    for method in [MOVE_CHECK, MOVE_RUN] {
        if method == MOVE_RUN {
            assert_eq!(
                fixture.call(MOVE_CHECK, &forward("s1")).await,
                Ok(ok_check())
            );
        }
        let (release, reached) = stop_store_work();
        let module = fixture.module.clone();
        let working =
            tokio::spawn(
                async move { handle(&module, &wire::encode(method, &forward("s1"))).await },
            );
        reached.await.unwrap();
        let before = fixture.dump();
        let retire = crate::retire::Retire::new(
            crate::retire::tests::support_tests::nothing_listed(),
            fixture.module.retire_host().unwrap(),
        );
        let named = std::collections::BTreeSet::from([AGENT.to_owned()]);
        for (_, session) in names() {
            assert!(retire.host.frozen(&session), "{method}: {session}");
            assert_eq!(
                retire.delete_chat(AGENT, &session, &named).await,
                Ok(crate::retire::Done::Later),
                "{method}: {session}"
            );
            assert_eq!(decided(&fixture, &session), None);
            // The retire let its hold go: the chat is served as before.
            assert_eq!(fixture.gate().retired(&session), None);
        }
        assert_eq!(fixture.dump(), before);
        release.send(()).unwrap();
        let answer = working.await.unwrap().unwrap();
        assert_eq!(answer["state"], "done", "{method}: {answer}");
    }
    // With the operations over, nothing of theirs holds the chat ids.
    let host = fixture.module.retire_host().unwrap();
    for (_, session) in names() {
        assert!(!host.frozen(&session));
    }
}

/// A retire that holds a chat id first: every switch operation is refused
/// before it holds or writes anything, with the retire's word.
#[tokio::test]
async fn a_retire_holding_a_chat_first_refuses_every_switch_operation() {
    let _serial = SERIAL.lock().await;
    for (state, code) in [
        (Retired::Deciding, CHAT_HELD),
        (Retired::Deleting, SESSION_RETIRED),
        (Retired::Deleted, SESSION_RETIRED),
    ] {
        for (_, session) in names() {
            let fixture = Fixture::new();
            assert_eq!(
                fixture.call(MOVE_CHECK, &forward("s1")).await,
                Ok(ok_check())
            );
            let before = fixture.dump();
            let pages = fixture.pages();
            fixture.gate().hold_retired(&session, state);
            for (method, params) in [
                (MOVE_CHECK, forward("s2")),
                (MOVE_RUN, forward("s1")),
                (WRAPUP_START, wrapup_params("w1")),
            ] {
                if method == WRAPUP_START && session != "oc-synthetic" {
                    continue;
                }
                let refusal = fixture.call(method, &params).await.unwrap_err();
                assert_eq!(
                    refusal.code, code,
                    "{state:?} {session} {method}: {refusal:?}"
                );
                if state == Retired::Deciding {
                    assert_eq!(
                        refusal.detail,
                        Some(json!({"cause": "retire_deciding"})),
                        "{method}"
                    );
                }
                assert!(!fixture.gate().switch_held("opencode2", "oc-synthetic"));
                assert!(!fixture.gate().switch_held("claude-code", "cc-synthetic"));
            }
            assert_eq!(fixture.dump(), before, "{state:?} {session}");
            assert_eq!(fixture.pages(), pages, "no list was read");
            assert!(!fixture.module.has_worker("opencode2", "oc-synthetic"));
        }
    }
}

/// The hold itself refuses a chat id a retire holds, under the journal
/// lock: a retire that set its hold after an operation's first look and
/// before its hold still wins, and the operation holds nothing.
#[tokio::test]
async fn the_switch_hold_refuses_a_chat_id_a_retire_holds() {
    let _serial = SERIAL.lock().await;
    for state in [Retired::Deciding, Retired::Deleting, Retired::Deleted] {
        for (_, session) in names() {
            let fixture = Fixture::new();
            fixture.gate().hold_retired(&session, state);
            for kind in [SwitchKind::Check, SwitchKind::Run] {
                assert!(fixture
                    .module
                    .journal()
                    .hold_for_switch(&names(), kind, &destination())
                    .is_none());
                assert!(!fixture.gate().switch_held("opencode2", "oc-synthetic"));
                assert!(!fixture.gate().switch_held("claude-code", "cc-synthetic"));
            }
        }
    }
}

/// A chat id the store records as closed by a retire of an earlier process,
/// which this process's gate does not hold: every switch operation is
/// refused `session_retired` after one read, before any hold or write.
#[tokio::test]
async fn a_chat_closed_in_the_store_by_an_earlier_process_is_refused_with_nothing_written() {
    let _serial = SERIAL.lock().await;
    for state in ["deleting", "deleted", "parked"] {
        for (_, session) in names() {
            let mut fixture = Fixture::new();
            assert_eq!(
                fixture.call(MOVE_CHECK, &forward("s1")).await,
                Ok(ok_check())
            );
            Connection::open(fixture.path("context.db"))
                .unwrap()
                .execute(
                    "INSERT INTO retire_chats (session, agent_id, state, state_at) VALUES (?1, ?2, ?3, 1)",
                    rusqlite::params![session, AGENT, state],
                )
                .unwrap();
            let before = fixture.dump();
            let pages = fixture.pages();
            // The check's answer is still remembered in this process, so the
            // run gets past `not_checked` to the retire's look.
            for method in [MOVE_RUN, MOVE_CHECK] {
                let params = if method == MOVE_RUN {
                    forward("s1")
                } else {
                    forward("s2")
                };
                let refusal = fixture.call(method, &params).await.unwrap_err();
                assert_eq!(refusal.code, SESSION_RETIRED, "{state} {session} {method}");
            }
            if session == "oc-synthetic" {
                let refusal = fixture
                    .call(WRAPUP_START, &wrapup_params("w1"))
                    .await
                    .unwrap_err();
                assert_eq!(refusal.code, SESSION_RETIRED, "{state}");
            }
            // A new process, whose gate knows nothing of the retire.
            fixture.restart();
            assert_eq!(fixture.gate().retired(&session), None);
            let refusal = fixture.call(MOVE_CHECK, &forward("s3")).await.unwrap_err();
            assert_eq!(refusal.code, SESSION_RETIRED, "{state} {session} restarted");
            assert!(!fixture.gate().switch_held("opencode2", "oc-synthetic"));
            assert_eq!(fixture.dump(), before, "{state} {session}");
            assert_eq!(fixture.pages(), pages, "no list was read");
        }
    }
}

/// The fence of the old chat name, as the mover keys it.
fn fence(fixture: &Fixture) -> Option<String> {
    Connection::open(fixture.path("context.db"))
        .unwrap()
        .query_row(
            "SELECT value FROM schema_migrations_meta WHERE key = ?1",
            [crate::move_in::fence_key("opencode2", "oc-synthetic")],
            |row| row.get(0),
        )
        .optional()
        .unwrap()
}

fn unowned(fixture: &Fixture) -> Vec<(&'static str, usize)> {
    let conn = Connection::open(fixture.path("context.db")).unwrap();
    crate::retire::move_records::MoveRecords::read(&conn)
        .unwrap()
        .unowned()
        .collect()
}

/// The service's record of a finished move is one of the move's records:
/// a retire of the old chat id deletes it, by its exact key, together with
/// the mover's fence for the same name.
#[tokio::test]
async fn a_retire_deletes_the_service_record_with_the_movers_fence() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    assert_eq!(
        fixture.call(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    assert_eq!(
        fixture.call(MOVE_RUN, &forward("s1")).await.unwrap()["state"],
        "done"
    );
    assert!(service_record(&fixture).is_some());
    assert!(fence(&fixture).is_some());
    assert_eq!(unowned(&fixture), []);
    let retire = crate::retire::Retire::new(
        crate::retire::tests::support_tests::nothing_listed(),
        fixture.module.retire_host().unwrap(),
    );
    let named = std::collections::BTreeSet::from([AGENT.to_owned()]);
    assert_eq!(
        retire.delete_chat(AGENT, "oc-synthetic", &named).await,
        Ok(crate::retire::Done::Deleted)
    );
    assert_eq!(service_record(&fixture), None);
    assert_eq!(fence(&fixture), None);
}

/// The service's record is never read as the mover's progress, whatever it
/// holds: a record a newer build wrote (another version) may carry fields
/// a plan's progress carries, such as `state: "staging"`, which a retire
/// skips as a move's scratch. Beside a finished move it is still deleted
/// with the mover's fence.
#[tokio::test]
async fn a_service_record_that_looks_like_progress_is_still_deleted_with_its_fence() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    assert_eq!(
        fixture.call(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    assert_eq!(
        fixture.call(MOVE_RUN, &forward("s1")).await.unwrap()["state"],
        "done"
    );
    let newer = json!({
        "version": 2,
        "state": "staging",
        "target": {"runner": "thalamus-harness", "harness": "claude-code", "session": "cc-synthetic"},
    });
    Connection::open(fixture.path("context.db"))
        .unwrap()
        .execute(
            "UPDATE schema_migrations_meta SET value = ?1 WHERE key = ?2",
            rusqlite::params![newer.to_string(), record_key("opencode2", "oc-synthetic")],
        )
        .unwrap();
    assert_eq!(service_record(&fixture), Some(newer.to_string()));
    let retire = crate::retire::Retire::new(
        crate::retire::tests::support_tests::nothing_listed(),
        fixture.module.retire_host().unwrap(),
    );
    let named = std::collections::BTreeSet::from([AGENT.to_owned()]);
    assert_eq!(
        retire.delete_chat(AGENT, "oc-synthetic", &named).await,
        Ok(crate::retire::Done::Deleted)
    );
    assert_eq!(service_record(&fixture), None);
    assert_eq!(fence(&fixture), None);
}

/// The limit: after a crash between the service's record and the mover's
/// first write, no fence owns the record. A retire of that chat finishes
/// and leaves the record (two chat names, a runner and harness name and the
/// list's checksum, no message text), and `ck doctor` counts it as one
/// unowned move record.
#[tokio::test]
async fn a_lone_service_record_survives_a_retire_and_is_counted() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    write_service_record(
        &fixture,
        json!({"runner": "thalamus-harness", "harness": "claude-code", "session": "cc-synthetic"}),
        &"0".repeat(64),
    );
    let lone = service_record(&fixture).unwrap();
    assert_eq!(fence(&fixture), None);
    assert_eq!(
        unowned(&fixture),
        [(crate::harness_switch::RECORD_PREFIX, 1)]
    );
    let retire = crate::retire::Retire::new(
        crate::retire::tests::support_tests::nothing_listed(),
        fixture.module.retire_host().unwrap(),
    );
    let named = std::collections::BTreeSet::from([AGENT.to_owned()]);
    assert_eq!(
        retire.delete_chat(AGENT, "oc-synthetic", &named).await,
        Ok(crate::retire::Done::Deleted)
    );
    assert_eq!(
        decided(&fixture, "oc-synthetic").as_deref(),
        Some("deleted")
    );
    assert_eq!(service_record(&fixture), Some(lone));
    assert_eq!(
        unowned(&fixture),
        [(crate::harness_switch::RECORD_PREFIX, 1)]
    );
}

/// A successful wrap-up answer must not bypass a later retire merely because
/// the in-memory work map still holds that answer. Otherwise the same call
/// says "scheduled" after the chat's rows have been deleted.
#[tokio::test]
async fn independent_a_remembered_wrapup_answer_does_not_outlive_retire() {
    let _serial = SERIAL.lock().await;
    let fixture = super::wrapup_service_tests::cold_chat().await;
    let params = wrapup_params("retire-after-wrapup");
    let answer = fixture.call(WRAPUP_START, &params).await.unwrap();
    assert_eq!(answer["outcome"], "scheduled", "{answer}");
    let retire = crate::retire::Retire::new(
        crate::retire::tests::support_tests::nothing_listed(),
        fixture.module.retire_host().unwrap(),
    );
    let named = std::collections::BTreeSet::from([AGENT.to_owned()]);
    assert_eq!(
        retire.delete_chat(AGENT, "oc-synthetic", &named).await,
        Ok(crate::retire::Done::Deleted)
    );
    let repeated = fixture.call(WRAPUP_START, &params).await;
    assert_eq!(
        repeated.unwrap_err().code,
        SESSION_RETIRED,
        "a remembered answer replayed after the chat was deleted"
    );
}

/// A successful check answer must not bypass a later retire either. The
/// identical check has to see the newly closed source before claiming that a
/// move can run.
#[tokio::test]
async fn independent_a_remembered_check_answer_does_not_outlive_retire() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    let params = forward("retire-after-check");
    assert_eq!(fixture.call(MOVE_CHECK, &params).await, Ok(ok_check()));
    let retire = crate::retire::Retire::new(
        crate::retire::tests::support_tests::nothing_listed(),
        fixture.module.retire_host().unwrap(),
    );
    let named = std::collections::BTreeSet::from([AGENT.to_owned()]);
    assert_eq!(
        retire.delete_chat(AGENT, "oc-synthetic", &named).await,
        Ok(crate::retire::Done::Deleted)
    );
    let repeated = fixture.call(MOVE_CHECK, &params).await;
    assert_eq!(
        repeated.unwrap_err().code,
        SESSION_RETIRED,
        "a remembered check replayed after the chat was deleted"
    );
}
