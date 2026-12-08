//! A list from Entorhinal with a member this build does not know: the read
//! is unknown as a whole, the member's path is named in the log and kept
//! for `ck doctor`, and that record stays on this computer's store only.

use std::sync::Arc;

use serde_json::{json, Value};

use super::fixture_tests::{everything, seed_session, store, GONE, HARNESS};
use super::support_tests::{complete, TestHost};
use crate::retire::listing::{read_pages, Listing, RetiredChats, UNKNOWN_MEMBER};
use crate::retire::rows;
use crate::retire::wire::{decode_page, page_of, Answer};
use crate::retire::Retire;

/// The log line of an unknown read caused by an unknown member.
const MEMBER_LINE: &str = "Entorhinal's list has a member this build does not know; retire is paused until the module is updated";
/// The log line of an unknown read for any other reason.
const OTHER_LINE: &str = "could not be read in full; nothing is deleted until it can";

/// A reply the decoder reads, with one chat that is retired and opened here.
fn reply() -> Value {
    json!({"result": {
        "chats": [{
            "retired_agent_id": "agent-a",
            "agent_id": "agent-a",
            "opened_here": true,
            "harness": "pi",
            "session": "ses_1",
            "ref_kind": "pi-session",
            "ref": "r1",
            "also_held_by": [{"agent_id": "agent-b", "harness": "opencode"}]
        }],
        "next_cursor": null,
        "caught_up": true,
        "incarnation": "0123456789abcdef"
    }})
}

fn bytes(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap()
}

/// A change made to a reply.
type Change<'a> = Box<dyn Fn(&mut Value) + 'a>;

#[test]
fn an_unknown_member_is_named_by_its_place_and_never_by_its_value() {
    assert!(
        decode_page(&bytes(&reply())).is_ok(),
        "the base reply reads"
    );
    let value = json!("a value that must never be reported");
    let cases: Vec<(&str, Change<'_>)> = vec![
        (
            "beside_result",
            Box::new(|r: &mut Value| r["beside_result"] = value.clone()),
        ),
        (
            "result.generation",
            Box::new(|r: &mut Value| r["result"]["generation"] = value.clone()),
        ),
        (
            "result.chats[0].scope",
            Box::new(|r: &mut Value| r["result"]["chats"][0]["scope"] = value.clone()),
        ),
        (
            "result.chats[0].also_held_by[0].since",
            Box::new(|r: &mut Value| {
                r["result"]["chats"][0]["also_held_by"][0]["since"] = value.clone()
            }),
        ),
    ];
    for (path, change) in cases {
        let mut changed = reply();
        change(&mut changed);
        let error = decode_page(&bytes(&changed)).unwrap_err();
        assert_eq!(error, format!("{UNKNOWN_MEMBER}{path}"));
        assert!(!error.contains("never be reported"), "{error}");
    }
    // A very long member name is cut, so the record stays small.
    let mut long = reply();
    long["result"]["chats"][0]["x".repeat(500)] = json!(1);
    let error = decode_page(&bytes(&long)).unwrap_err();
    let path = crate::retire::listing::unknown_member_path(&error).unwrap();
    assert_eq!(path.chars().count(), 200);
    assert!(path.starts_with("result.chats[0].xxx"));
    // A member with an empty name still has a place to report.
    let mut empty = reply();
    empty["result"][""] = json!(1);
    assert_eq!(
        decode_page(&bytes(&empty)).unwrap_err(),
        format!("{UNKNOWN_MEMBER}result.(empty)")
    );
    // A refusal and a missing member are not unknown members.
    for other in [
        json!({"code": "caller_forbidden", "message": "no"}),
        json!({"result": {"chats": [], "caught_up": true, "incarnation": "x"}}),
    ] {
        let error = decode_page(&bytes(&other)).unwrap_err();
        assert!(!error.starts_with(UNKNOWN_MEMBER), "{error}");
    }
}

/// Entorhinal answering every page the same way, through the real decoder
/// and paging loop.
struct Answering(fn() -> Answer, bool);

impl RetiredChats for Answering {
    async fn read(&self) -> Listing {
        let (answer, endless) = (self.0, self.1);
        let mut page = 0u64;
        read_pages(|_| {
            page += 1;
            let mut answered = page_of(answer());
            // A list whose every page points on to another.
            if endless {
                if let Ok(answered) = &mut answered {
                    answered.next_cursor = Some(format!("cursor-{page}"));
                }
            }
            async move { answered }
        })
        .await
    }
}

fn with_member() -> Answer {
    let mut changed = reply();
    changed["result"]["chats"][0]["scope"] = json!("workspace");
    Some(Ok(bytes(&changed)))
}

fn no_answer() -> Answer {
    None
}

fn refused() -> Answer {
    Some(Ok(bytes(
        &json!({"code": "unavailable", "message": "starting"}),
    )))
}

fn empty_page() -> Answer {
    Some(Ok(bytes(&json!({"result": {
        "chats": [], "next_cursor": null, "caught_up": true, "incarnation": "x"
    }}))))
}

fn fresh() -> (tempfile::TempDir, Arc<TestHost>) {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    let host = Arc::new(TestHost::new(conn, dir.path()));
    (dir, host)
}

fn recorded(host: &TestHost) -> Option<(String, i64)> {
    rows::unknown_member(&host.conn.lock().unwrap()).unwrap()
}

/// Run `rounds` rounds of a fresh module start against `answering` and
/// return the log.
async fn rounds(host: &Arc<TestHost>, answering: Answering, rounds: usize) -> String {
    let log = crate::test_log::capture();
    let retire = Retire::new(answering, Arc::clone(host));
    for _ in 0..rounds {
        retire.check().await;
    }
    log.text()
}

#[tokio::test(start_paused = true)]
async fn each_reason_a_read_is_unknown_is_logged_in_its_own_words_once_per_start() {
    // An unknown member: its own line, once per start, naming the path; the
    // path is recorded for the doctor.
    let (_dir, host) = fresh();
    let log = rounds(&host, Answering(with_member, false), 3).await;
    assert_eq!(log.matches(MEMBER_LINE).count(), 1, "{log}");
    assert!(log.contains("result.chats[0].scope"), "{log}");
    assert!(!log.contains(OTHER_LINE), "{log}");
    assert_eq!(recorded(&host).unwrap().0, "result.chats[0].scope");
    // The next start logs it again, once.
    let log = rounds(&host, Answering(with_member, false), 2).await;
    assert_eq!(log.matches(MEMBER_LINE).count(), 1, "{log}");

    // No answer in time, a refusal, and a list longer than the page limit
    // keep the other wording, once per start, and record nothing.
    for answering in [
        Answering(no_answer, false),
        Answering(refused, false),
        Answering(empty_page, true),
    ] {
        let (_dir, host) = fresh();
        let log = rounds(&host, answering, 2).await;
        assert_eq!(log.matches(OTHER_LINE).count(), 1, "{log}");
        assert!(!log.contains(MEMBER_LINE), "{log}");
        assert_eq!(recorded(&host), None);
    }

    // Both reasons in one start: each is logged once, in its own words.
    let (_dir, host) = fresh();
    let log = crate::test_log::capture();
    let script = super::support_tests::Listed::with([
        Listing::Unknown("no answer in time".into()),
        Listing::Unknown(format!("{UNKNOWN_MEMBER}result.generation")),
        Listing::Unknown("no answer in time".into()),
        Listing::Unknown(format!("{UNKNOWN_MEMBER}result.generation")),
    ]);
    let retire = Retire::new(script, Arc::clone(&host));
    for _ in 0..4 {
        retire.check().await;
    }
    let log = log.text();
    assert_eq!(log.matches(MEMBER_LINE).count(), 1, "{log}");
    assert_eq!(log.matches(OTHER_LINE).count(), 1, "{log}");
}

#[tokio::test(start_paused = true)]
async fn the_record_keeps_when_it_was_first_seen_and_a_complete_read_removes_it() {
    let (_dir, host) = fresh();
    let script = super::support_tests::Listed::with([
        Listing::Unknown(format!("{UNKNOWN_MEMBER}result.generation")),
        Listing::Unknown(format!("{UNKNOWN_MEMBER}result.generation")),
        // A read unknown for another reason keeps what was recorded.
        Listing::Unknown("no answer in time".into()),
        Listing::Unknown(format!("{UNKNOWN_MEMBER}result.chats[0].scope")),
        complete(Vec::new(), true),
    ]);
    let retire = Retire::new(script, Arc::clone(&host));
    retire.check().await;
    let (path, _) = recorded(&host).unwrap();
    assert_eq!(path, "result.generation");
    // Give the existing record a date a fresh write can't reproduce, even
    // when the next listing is processed in the same clock tick.
    let since = 1_i64;
    assert_eq!(
        host.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE schema_migrations_meta SET value = json_set(value, '$.since_ms', ?1)
                 WHERE key = ?2",
                rusqlite::params![since, rows::UNKNOWN_MEMBER_KEY],
            )
            .unwrap(),
        1
    );
    retire.check().await;
    assert_eq!(recorded(&host), Some((path.clone(), since)));
    retire.check().await;
    assert_eq!(recorded(&host), Some((path, since)));
    retire.check().await;
    let (path, later) = recorded(&host).unwrap();
    assert_eq!(path, "result.chats[0].scope");
    assert!(later > since);
    retire.check().await;
    assert_eq!(recorded(&host), None);
}

#[test]
fn the_record_is_local_to_this_computers_store() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    assert!(seed_session(&conn, GONE, HARNESS, 3).is_empty());
    let outbox = |conn: &rusqlite::Connection| -> i64 {
        conn.query_row("SELECT count(*) FROM replica_outbox", [], |row| row.get(0))
            .unwrap()
    };
    let before = outbox(&conn);
    assert!(rows::note_unknown_member(&conn, "result.generation", 1).unwrap());
    // Memory sharing captures nothing of it: no trigger watches the table,
    // and no outbox row was written.
    let watched: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_schema WHERE type = 'trigger' AND tbl_name = 'schema_migrations_meta'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(watched, 0);
    assert_eq!(outbox(&conn), before);
    // An agent move carries only the chat tables it names.
    assert!(crate::agent_data::moved::MOVED
        .iter()
        .all(|table| table.name != "schema_migrations_meta"));
    // A retire's delete of a chat leaves it.
    crate::retire::delete::delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
    assert_eq!(
        rows::unknown_member(&conn).unwrap(),
        Some(("result.generation".into(), 1))
    );
    // The rollback to 113 removes it with the retire's other keys, and
    // leaves keys that are not the retire's.
    crate::retire::metadata::test_guard::insert_unclassified_fixture(
        &conn,
        "not_the_retires",
        "1",
        "check that rollback preserves unrelated historical metadata",
    )
    .unwrap();
    drop(conn);
    let path = dir.path().join("context.db");
    crate::context_migrations::tests_114::discard_empty_import_tables(&path);
    crate::context_db::rollback_context_114(&path).unwrap();
    let conn = rusqlite::Connection::open(path).unwrap();
    let keys: Vec<String> = conn
        .prepare("SELECT key FROM schema_migrations_meta WHERE key IN (?1, 'not_the_retires')")
        .unwrap()
        .query_map([rows::UNKNOWN_MEMBER_KEY], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(keys, ["not_the_retires"]);
}
