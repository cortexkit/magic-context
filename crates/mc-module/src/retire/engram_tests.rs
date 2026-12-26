//! After a chat is deleted, Engram is asked to discard this module's stream
//! in each session the chat was held in (`session.discard`), retried until
//! it succeeds, never for a chat left stored, and never undoing the delete.

use std::sync::Arc;

use cortexkit_role_compaction::read::SessionRef;
use serde_json::{json, Value};

use super::fixture_tests::{seed_session, store, AGENT, GONE, HARNESS, OTHER};
use super::support_tests::{keep_state, TestHost};
use crate::client::DoorRefusal;
use crate::retire::rows::{self, Role, Row};
use crate::retire::{discard_outcome, engram_ref, Discard, Retire};

const RUNNER: &str = "thalamus-harness";

fn refusal(code: &str) -> DoorRefusal {
    DoorRefusal {
        code: code.into(),
        message: code.into(),
        detail: None,
    }
}

/// The retired chat held in `sessions.db` under one runner and stamped
/// under another harness, already deleted.
async fn deleted() -> (
    Arc<Retire<Arc<super::support_tests::Listed>, Arc<TestHost>>>,
    Arc<TestHost>,
    tempfile::TempDir,
) {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    for session in [GONE, OTHER] {
        assert!(seed_session(&conn, session, HARNESS, 1).is_empty());
    }
    for (runner, harness) in [(RUNNER, HARNESS), ("broca", HARNESS)] {
        rows::insert(
            &conn,
            &Row {
                session: SessionRef::new(runner, harness, GONE),
                agent_id: AGENT.into(),
                role: Role::Head,
            },
            1,
        )
        .unwrap();
    }
    let host = Arc::new(TestHost::new(conn, dir.path()));
    keep_state(&host.store, &SessionRef::new(RUNNER, HARNESS, GONE));
    let retire = Retire::new(super::support_tests::nothing_listed(), Arc::clone(&host));
    super::support_tests::delete_recorded(&retire, AGENT).await;
    assert_eq!(
        rows::decided(&host.conn.lock().unwrap(), GONE)
            .unwrap()
            .map(|(state, _)| state)
            .as_deref(),
        Some("deleted")
    );
    (retire, host, dir)
}

fn pending(host: &TestHost) -> Vec<(String, Vec<String>)> {
    rows::pending_discards(&host.conn.lock().unwrap()).unwrap()
}

fn refs() -> Vec<String> {
    let mut refs = vec![
        engram_ref(RUNNER, HARNESS, GONE),
        engram_ref("broca", HARNESS, GONE),
    ];
    refs.sort();
    refs
}

#[tokio::test]
async fn a_deleted_chat_is_discarded_in_every_session_it_was_held_in_once() {
    let (retire, host, _dir) = deleted().await;
    // Recorded with the decision, asked only once the chat is deleted.
    assert_eq!(pending(&host), [(GONE.to_owned(), refs())]);
    assert!(host.discarded.lock().unwrap().is_empty());
    retire.discard_pending().await;
    let mut asked = host.discarded.lock().unwrap().clone();
    asked.sort();
    assert_eq!(asked, refs());
    assert!(pending(&host).is_empty());
    // Nothing is asked again.
    retire.discard_pending().await;
    assert_eq!(host.discarded.lock().unwrap().len(), 2);
}

/// A refusal Engram's contract says to retry (an unreleased cut, a lease
/// being acquired, the door not serving), or no answer in time, leaves the
/// discard pending; a later round succeeds. The delete stays done.
#[tokio::test]
async fn a_discard_refused_for_now_stays_pending_and_succeeds_later() {
    for code in [
        "trim_cut_reserved",
        "lease_acquiring",
        "lease_unavailable",
        "unavailable",
    ] {
        let (retire, host, _dir) = deleted().await;
        host.discard_answers
            .lock()
            .unwrap()
            .extend([Err(refusal(code)), Err(refusal(code))]);
        let log = crate::test_log::capture();
        retire.discard_pending().await;
        assert_eq!(pending(&host), [(GONE.to_owned(), refs())], "{code}");
        assert_eq!(log.count("Engram did not discard"), 0, "{code}");
        assert_eq!(
            rows::decided(&host.conn.lock().unwrap(), GONE)
                .unwrap()
                .map(|(state, _)| state)
                .as_deref(),
            Some("deleted")
        );
        retire.discard_pending().await;
        assert!(pending(&host).is_empty(), "{code}");
    }
}

#[tokio::test]
async fn door_maintenance_busy_discard_retries_without_warning_and_clears_on_a_floor() {
    let (retire, host, _dir) = deleted().await;
    host.discard_answers.lock().unwrap().extend([
        Err(refusal("busy")),
        Err(refusal("busy")),
        Ok(json!({"floor": 42})),
        Ok(json!({"floor": 42})),
    ]);
    let log = crate::test_log::capture();
    retire.discard_pending().await;
    assert_eq!(pending(&host), [(GONE.to_owned(), refs())]);
    retire.discard_pending().await;
    assert!(pending(&host).is_empty());
    let mut asked = host.discarded.lock().unwrap().clone();
    asked.sort();
    let twice: Vec<_> = refs().into_iter().flat_map(|r| [r.clone(), r]).collect();
    assert_eq!(asked, twice);
    assert_eq!(log.count("Engram did not discard"), 0, "{}", log.text());
}

#[tokio::test]
async fn door_maintenance_recovery_pending_discard_warns_once_per_stream() {
    let (retire, host, _dir) = deleted().await;
    host.discard_answers
        .lock()
        .unwrap()
        .extend((0..4).map(|_| Err(refusal("restore_recovery_pending"))));
    let log = crate::test_log::capture();
    for _ in 0..2 {
        retire.discard_pending().await;
        assert_eq!(pending(&host), [(GONE.to_owned(), refs())]);
        let text = log.text();
        let repair_lines: Vec<_> = text
            .lines()
            .filter(|line| line.contains("the operator repairs Engram's restore recovery"))
            .collect();
        assert_eq!(repair_lines.len(), 2, "{text}");
        for session_ref in refs() {
            assert_eq!(
                repair_lines
                    .iter()
                    .filter(|line| line.contains(&session_ref))
                    .count(),
                1,
                "{text}",
            );
        }
        assert_eq!(
            log.count("gave an answer this build does not know"),
            0,
            "{text}"
        );
    }
    assert_eq!(host.discarded.lock().unwrap().len(), 4);
}

#[test]
fn door_maintenance_discard_defaults_to_unrecognised() {
    assert_eq!(
        discard_outcome(&Err(refusal("a_future_door_code"))),
        Discard::Unrecognised("refused a_future_door_code: a_future_door_code".into()),
    );
}

/// Before Engram's build with the method is placed, its door refuses an
/// unknown method: the discard stays pending, and the warning is logged
/// once per start, not once per attempt.
#[tokio::test]
async fn an_answer_this_build_does_not_know_stays_pending_and_is_logged_once_per_start() {
    let (retire, host, _dir) = deleted().await;
    let unknown = || {
        Err(DoorRefusal {
            code: "invalid_request".into(),
            message: "unknown method session.discard".into(),
            detail: Some(json!({"method": "session.discard", "service": "session-door"})),
        })
    };
    host.discard_answers.lock().unwrap().extend([
        unknown(),
        unknown(),
        unknown(),
        unknown(),
        Ok(json!({"floorless": true})),
    ]);
    let log = crate::test_log::capture();
    retire.discard_pending().await;
    retire.discard_pending().await;
    assert_eq!(
        log.count("gave an answer this build does not know"),
        1,
        "{}",
        log.text()
    );
    assert_eq!(pending(&host), [(GONE.to_owned(), refs())]);
    retire.discard_pending().await;
    assert_eq!(
        pending(&host).len(),
        1,
        "a reply without a floor is not a success"
    );
}

/// A chat left stored asks Engram for nothing.
#[tokio::test]
async fn a_chat_left_stored_is_never_discarded() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    assert!(seed_session(&conn, GONE, HARNESS, 1).is_empty());
    for (runner, agent) in [(RUNNER, AGENT), ("broca", "agent-live")] {
        rows::insert(
            &conn,
            &Row {
                session: SessionRef::new(runner, HARNESS, GONE),
                agent_id: agent.into(),
                role: Role::Head,
            },
            1,
        )
        .unwrap();
    }
    // A table this build does not know leaves the chat stored.
    conn.execute_batch("CREATE TABLE mystery (session_id TEXT)")
        .unwrap();
    let before = super::fixture_tests::dump_without_retire(&conn);
    let host = Arc::new(TestHost::new(conn, dir.path()));
    let retire = Retire::new(super::support_tests::nothing_listed(), Arc::clone(&host));
    super::support_tests::delete_recorded(&retire, AGENT).await;
    assert_eq!(
        super::fixture_tests::dump_without_retire(&host.conn.lock().unwrap()),
        before
    );
    retire.discard_pending().await;
    assert!(pending(&host).is_empty());
    assert!(host.discarded.lock().unwrap().is_empty());
}

/// A stream of the erased chat [`GONE`], under `session`.
fn erased(session: &str) -> rows::ErasedStream {
    rows::ErasedStream {
        chat: GONE.into(),
        runner: RUNNER.into(),
        harness: HARNESS.into(),
        session: session.into(),
    }
}

/// The id [`GONE`] had before a harness switch.
const BEFORE: &str = "before-switch";

type NothingListed = Arc<super::support_tests::Listed>;

/// A store that remembers the streams of the erased chat under both ids.
fn after_an_erase() -> (
    Arc<Retire<NothingListed, Arc<TestHost>>>,
    Arc<TestHost>,
    tempfile::TempDir,
) {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    rows::record_erased_streams(&conn, &[erased(GONE), erased(BEFORE)]).unwrap();
    let host = Arc::new(TestHost::new(conn, dir.path()));
    *host.streamed.lock().unwrap() = [GONE, BEFORE]
        .map(|session| SessionRef::new(RUNNER, HARNESS, session))
        .into();
    let retire = Retire::new(super::support_tests::nothing_listed(), Arc::clone(&host));
    (retire, host, dir)
}

/// The ids whose streams still wait for their discard.
fn erased_pending(host: &TestHost) -> Vec<String> {
    rows::erased_streams(&host.conn.lock().unwrap())
        .unwrap()
        .into_iter()
        .map(|(session_ref, stream)| {
            assert_eq!(session_ref, engram_ref(RUNNER, HARNESS, &stream.session));
            stream.session
        })
        .collect()
}

#[tokio::test]
async fn an_erased_chats_streams_are_discarded_and_a_refused_one_is_asked_again() {
    let (retire, host, _dir) = after_an_erase();
    host.discard_answers
        .lock()
        .unwrap()
        .extend([Err(refusal("lease_unavailable")), Ok(json!({"floor": 7}))]);
    assert!(retire.discard_pending().await, "one still waits");
    let asked = host.discarded.lock().unwrap().clone();
    let left = erased_pending(&host);
    assert_eq!((asked.len(), left.len()), (2, 1));
    assert_eq!(asked[0], engram_ref(RUNNER, HARNESS, &left[0]));

    for _ in 0..2 {
        assert!(!retire.discard_pending().await);
        assert!(erased_pending(&host).is_empty());
        assert_eq!(host.discarded.lock().unwrap().len(), 3);
    }
}

/// The id of an erased chat can come back, unlike a retired one's. While its
/// stream may be in use, here or on another computer, it is not discarded.
#[tokio::test]
async fn a_stream_in_use_again_is_not_discarded() {
    for (case, asked) in [
        ("served here again", Some(BEFORE)),
        ("held by a move", Some(BEFORE)),
        ("released to another computer", Some(BEFORE)),
        ("the project's removal is not through", None),
    ] {
        let (retire, host, _dir) = after_an_erase();
        match case {
            "served here again" => {
                keep_state(&host.store, &SessionRef::new(RUNNER, HARNESS, GONE));
            }
            "held by a move" => {
                host.frozen.lock().unwrap().insert(GONE.into());
            }
            "released to another computer" => {
                let mut streamed = host.streamed.lock().unwrap();
                streamed.retain(|one| one.session != GONE);
            }
            _ => {
                let conn = host.conn.lock().unwrap();
                conn.execute(
                    "INSERT INTO project_removal_chats (removal_id, computer, session, state)
                     VALUES (?1, ?2, ?3, 'started')",
                    ["b".repeat(32), "a".repeat(32), GONE.into()],
                )
                .unwrap();
            }
        }
        assert!(!retire.discard_pending().await, "{case}");
        let wanted: Vec<String> = asked
            .iter()
            .map(|session| engram_ref(RUNNER, HARNESS, session))
            .collect();
        assert_eq!(*host.discarded.lock().unwrap(), wanted, "{case}");
    }
}

fn sample(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

/// Engram's nine `session.discard` contract samples, pinned with their
/// checksums. Each discard reply or refusal is classified as the contract
/// says: a floor is done; `trim_cut_reserved` and `lease_acquiring` are
/// retried; a malformed request is not recognised and stays pending.
#[test]
fn engrams_discard_samples_are_pinned_and_classified() {
    let files: [(&str, &str); 10] = [
        (
            "01-empty.json",
            include_str!("../../testdata/engram-session-discard-v1/01-empty.json"),
        ),
        (
            "02-populated.json",
            include_str!("../../testdata/engram-session-discard-v1/02-populated.json"),
        ),
        (
            "03-repeated.json",
            include_str!("../../testdata/engram-session-discard-v1/03-repeated.json"),
        ),
        (
            "04-read-below-floor.json",
            include_str!("../../testdata/engram-session-discard-v1/04-read-below-floor.json"),
        ),
        (
            "05-admit-at-end.json",
            include_str!("../../testdata/engram-session-discard-v1/05-admit-at-end.json"),
        ),
        (
            "06-cut-with-stream.json",
            include_str!("../../testdata/engram-session-discard-v1/06-cut-with-stream.json"),
        ),
        (
            "07-cut-without-stream.json",
            include_str!("../../testdata/engram-session-discard-v1/07-cut-without-stream.json"),
        ),
        (
            "08-lease-acquiring.json",
            include_str!("../../testdata/engram-session-discard-v1/08-lease-acquiring.json"),
        ),
        (
            "09-invalid-session-ref.json",
            include_str!("../../testdata/engram-session-discard-v1/09-invalid-session-ref.json"),
        ),
        (
            "README.md",
            include_str!("../../testdata/engram-session-discard-v1/README.md"),
        ),
    ];
    let sums = include_str!("../../testdata/engram-session-discard-v1/SHA256SUMS");
    for (name, text) in files {
        use sha2::{Digest, Sha256};
        let line = format!("{:x}  {name}", Sha256::digest(text.as_bytes()));
        assert!(
            sums.lines().any(|sum| sum == line),
            "{name} does not match SHA256SUMS"
        );
    }
    assert_eq!(sums.lines().count(), files.len());
    let expected = [
        Some(Discard::Done),
        Some(Discard::Done),
        Some(Discard::Done),
        None,
        None,
        Some(Discard::Later),
        Some(Discard::Done),
        Some(Discard::Later),
        Some(Discard::Unrecognised(String::new())),
    ];
    for ((name, text), expected) in files.iter().zip(expected) {
        let record = sample(text);
        let answer = match (&record["reply"], &record["error"]) {
            (Value::Object(reply), _) => Ok(reply["result"].clone()),
            (_, Value::Object(error)) => Err(DoorRefusal {
                code: error["code"].as_str().unwrap().into(),
                message: error["message"].as_str().unwrap().into(),
                detail: error.get("detail").cloned(),
            }),
            _ => panic!("{name}: neither a reply nor an error"),
        };
        let Some(expected) = expected else {
            // A read or an admit: other methods of the door.
            assert_ne!(record["method"], "session.discard", "{name}");
            continue;
        };
        assert_eq!(record["method"], "session.discard", "{name}");
        match (discard_outcome(&answer), expected) {
            (Discard::Unrecognised(_), Discard::Unrecognised(_)) => {}
            (found, expected) => assert_eq!(found, expected, "{name}"),
        }
    }
}
