//! Entorhinal's `agent.retired_chats` samples (`testdata/agent-retired-chats-v1`,
//! recorded from its real handler) through the real decoder, the paging
//! loop and the decision; and every strictness rule on mutated copies.

use std::collections::HashMap;
use std::sync::Arc;

use cortexkit_role_compaction::read::SessionRef;
use serde_json::{json, Value};

use super::fixture_tests::{seed_session, store};
use super::support_tests::{keep_state, TestHost};
use crate::agent_data::journal::{Import, Imports};
use crate::retire::listing::{read_pages, Listing, RetiredChats};
use crate::retire::rows::Role;
use crate::retire::wire::{decode_page, page_of, request};
use crate::retire::{round, Retire, REPEAT_AFTER};

const SAMPLES: &[u8] =
    include_bytes!("../../testdata/agent-retired-chats-v1/agent-retired-chats.json");
const SUMS: &str = include_str!("../../testdata/agent-retired-chats-v1/SHA256SUMS");
/// The checksum Entorhinal published with the samples.
const PINNED: &str = "464e624c2484706cc4172afe98c6f5a10bb895665adce6210163c4d20ddf03d8";

fn records() -> Vec<Value> {
    serde_json::from_slice(SAMPLES).unwrap()
}

/// Record `n` (0-based, in the README's order).
fn record(n: usize) -> Value {
    records().swap_remove(n)
}

fn reply_bytes(n: usize) -> Vec<u8> {
    serde_json::to_vec(&record(n)["reply"]).unwrap()
}

#[test]
fn the_samples_are_pinned_byte_for_byte() {
    assert_eq!(crate::agent_data::snapshot::sha256_hex(SAMPLES), PINNED);
    assert_eq!(SUMS, format!("{PINNED}  agent-retired-chats.json\n"));
    assert_eq!(records().len(), 11);
}

#[test]
fn the_requests_are_the_samples_requests() {
    let as_value = |bytes: Vec<u8>| serde_json::from_slice::<Value>(&bytes).unwrap();
    assert_eq!(as_value(request(None, None)), record(0)["request"]);
    assert_eq!(as_value(request(None, Some(2))), record(7)["request"]);
    let cursor = record(7)["reply"]["result"]["next_cursor"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        as_value(request(Some(&cursor), Some(2))),
        record(8)["request"],
        "the cursor goes back unchanged"
    );
}

#[test]
fn each_sample_reply_decodes_as_recorded() {
    let empty = decode_page(&reply_bytes(0)).unwrap();
    assert!(empty.chats.is_empty() && empty.caught_up && empty.next_cursor.is_none());

    let direct = decode_page(&reply_bytes(1)).unwrap();
    assert_eq!(direct.chats.len(), 2);
    assert_eq!(
        direct
            .chats
            .iter()
            .map(|chat| chat.role)
            .collect::<Vec<_>>(),
        [None, Some(Role::Delegated)]
    );
    assert!(direct
        .chats
        .iter()
        .all(|chat| chat.agent_id == chat.retired_agent_id && chat.opened_here));

    let carried = decode_page(&reply_bytes(2)).unwrap();
    let carried = &carried.chats[0];
    assert!(!carried.opened_here && carried.harness.is_none() && carried.session.is_none());
    assert_eq!(
        (carried.ref_kind.as_str(), carried.reference.as_str()),
        ("broca-session", "2123456789abcdef0123456789abcdef")
    );

    for merged in [3, 4] {
        let page = decode_page(&reply_bytes(merged)).unwrap();
        assert_ne!(page.chats[0].agent_id, page.chats[0].retired_agent_id);
    }

    let shared = decode_page(&reply_bytes(5)).unwrap();
    assert_eq!(shared.chats[0].also_held_by.len(), 1);
    assert_eq!(shared.chats[0].also_held_by[0].harness, "pi");

    assert!(!decode_page(&reply_bytes(6)).unwrap().caught_up);
    assert!(decode_page(&reply_bytes(7)).unwrap().next_cursor.is_some());
    assert!(decode_page(&reply_bytes(8)).unwrap().next_cursor.is_none());

    for refused in [9, 10] {
        let error = decode_page(&reply_bytes(refused)).unwrap_err();
        assert!(error.contains("caller_forbidden"), "{error}");
    }
}

/// Entorhinal's replies served from the samples, by cursor, through the
/// real decoder and paging loop.
struct Served {
    pages: HashMap<Option<String>, Vec<u8>>,
}

impl Served {
    fn record(n: usize) -> Arc<Self> {
        Arc::new(Self {
            pages: HashMap::from([(None, reply_bytes(n))]),
        })
    }

    fn two_pages() -> Arc<Self> {
        let cursor = record(7)["reply"]["result"]["next_cursor"]
            .as_str()
            .unwrap()
            .to_owned();
        Arc::new(Self {
            pages: HashMap::from([(None, reply_bytes(7)), (Some(cursor), reply_bytes(8))]),
        })
    }
}

impl RetiredChats for Arc<Served> {
    async fn read(&self) -> Listing {
        read_pages(|cursor| {
            let answer = self.pages.get(&cursor).cloned().map(Ok);
            async move { page_of(answer) }
        })
        .await
    }
}

#[tokio::test]
async fn two_sample_pages_read_through_the_loop_are_one_complete_list() {
    let Listing::Complete { chats, caught_up } = Served::two_pages().read().await else {
        panic!("the two recorded pages are not one complete list");
    };
    assert!(caught_up);
    assert_eq!(
        chats
            .iter()
            .filter_map(|chat| chat.session.clone())
            .collect::<Vec<_>>(),
        ["alfonso:bg_page0", "alfonso:bg_page1", "alfonso:bg_page2"]
    );
}

/// What a sample does to a store holding every chat it names: two reads a
/// minute apart, then each chat's record.
async fn decided(
    served: Arc<Served>,
    imports: Imports,
) -> (tempfile::TempDir, Arc<TestHost>, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    let mut sessions = Vec::new();
    for record in records() {
        for chat in record["reply"]["result"]["chats"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if let Some(session) = chat["session"].as_str() {
                if !sessions.contains(&session.to_owned()) {
                    assert!(seed_session(&conn, session, "broca", 1).is_empty());
                    sessions.push(session.to_owned());
                }
            }
        }
    }
    // The chat carried in by a move and never opened here.
    assert!(seed_session(&conn, "carried-in", "broca", 1).is_empty());
    sessions.push("carried-in".into());
    let host = Arc::new(TestHost::new(conn, dir.path()));
    for session in &sessions {
        keep_state(&host.store, &SessionRef::new("broca", "broca", session));
    }
    *host.imports.lock().unwrap() = imports;
    let retire = Retire::new(served, Arc::clone(&host));
    retire.check().await;
    tokio::time::advance(REPEAT_AFTER).await;
    retire.check().await;
    (dir, host, sessions)
}

fn outcome(host: &TestHost, session: &str) -> String {
    host.conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT state || COALESCE(':' || reason, '') FROM retire_chats WHERE session = ?1",
            [session],
            |row| row.get(0),
        )
        .unwrap_or_else(|_| "untouched".into())
}

fn ref_found(host: &TestHost) -> Vec<(String, String)> {
    host.conn
        .lock()
        .unwrap()
        .prepare("SELECT ref, found FROM retire_refs ORDER BY ref")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[tokio::test(start_paused = true)]
async fn each_sample_case_through_the_decision() {
    let none = || Imports::Read(Vec::new());
    // 1. Nothing retired: nothing touched.
    let (_dir, host, sessions) = decided(Served::record(0), none()).await;
    assert!(sessions
        .iter()
        .all(|session| outcome(&host, session) == "untouched"));
    // 2. Retired directly, a head chat and a delegated one: both deleted.
    let (_dir, host, _) = decided(Served::record(1), none()).await;
    assert_eq!(
        outcome(&host, "alfonso:head:agent_00000000000007a1"),
        "deleted"
    );
    assert_eq!(outcome(&host, "alfonso:bg_0123456789abcdef"), "deleted");
    assert_eq!(outcome(&host, "alfonso:bg_page0"), "untouched");
    // 3. Carried in by a move and never opened: found by an activated
    // import of its ref, or nothing stored here.
    let (_dir, host, _) = decided(Served::record(2), none()).await;
    assert_eq!(
        ref_found(&host),
        [(
            "2123456789abcdef0123456789abcdef".into(),
            round::NOTHING_STORED_HERE.into()
        )]
    );
    assert_eq!(outcome(&host, "carried-in"), "untouched");
    let imported = Imports::Read(vec![Import {
        ref_kind: "broca-session".into(),
        reference: "2123456789abcdef0123456789abcdef".into(),
        runner: "broca".into(),
        harness: "broca".into(),
        session: "carried-in".into(),
    }]);
    let (_dir, host, _) = decided(Served::record(2), imported).await;
    assert_eq!(outcome(&host, "carried-in"), "deleted");
    assert!(ref_found(&host).is_empty());
    // 4 and 5. Reached through one merge, or a chain of two: deleted.
    let (_dir, host, _) = decided(Served::record(3), none()).await;
    assert_eq!(
        outcome(&host, "alfonso:head:agent_00000000000007b1"),
        "deleted"
    );
    let (_dir, host, _) = decided(Served::record(4), none()).await;
    assert_eq!(
        outcome(&host, "alfonso:head:agent_00000000000007b2"),
        "deleted"
    );
    // 6. Another agent holds the chat id: left stored whole.
    let (_dir, host, _) = decided(Served::record(5), none()).await;
    assert_eq!(
        outcome(&host, "5123456789abcdef0123456789abcdef"),
        format!("left_stored:{}", round::HELD_BY_ANOTHER)
    );
    // 7. Not caught up: left stored.
    let (_dir, host, _) = decided(Served::record(6), none()).await;
    assert_eq!(
        outcome(&host, "alfonso:head:agent_00000000000007a1"),
        format!("left_stored:{}", round::NOT_CAUGHT_UP)
    );
    // 8. Two pages: every chat of both deleted.
    let (_dir, host, _) = decided(Served::two_pages(), none()).await;
    for session in ["alfonso:bg_page0", "alfonso:bg_page1", "alfonso:bg_page2"] {
        assert_eq!(outcome(&host, session), "deleted", "{session}");
    }
    // 9. Refused: the list is unknown, nothing touched.
    for refused in [9, 10] {
        let (_dir, host, sessions) = decided(Served::record(refused), none()).await;
        assert!(sessions
            .iter()
            .all(|session| outcome(&host, session) == "untouched"));
    }
}

/// `record`'s reply with `change` applied to its result.
fn mutated(n: usize, change: impl FnOnce(&mut Value)) -> Vec<u8> {
    let mut reply = record(n)["reply"].clone();
    change(&mut reply);
    serde_json::to_vec(&reply).unwrap()
}

#[test]
fn every_strictness_rule_makes_the_page_unreadable() {
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "a member beside the result",
            mutated(1, |r| r["extra"] = json!(1)),
        ),
        (
            "an unknown member of the result",
            mutated(1, |r| r["result"]["generation"] = json!(3)),
        ),
        (
            "an unknown member of a chat",
            mutated(1, |r| r["result"]["chats"][0]["scope"] = json!("x")),
        ),
        (
            "an unknown member of also_held_by",
            mutated(5, |r| {
                r["result"]["chats"][0]["also_held_by"][0]["since"] = json!(1)
            }),
        ),
        (
            "harness set for a chat never opened here",
            mutated(2, |r| r["result"]["chats"][0]["harness"] = json!("broca")),
        ),
        (
            "session set for a chat never opened here",
            mutated(2, |r| r["result"]["chats"][0]["session"] = json!("s")),
        ),
        (
            "also_held_by set for a chat never opened here",
            mutated(2, |r| {
                r["result"]["chats"][0]["also_held_by"] =
                    json!([{"agent_id": "a", "harness": "pi"}])
            }),
        ),
        (
            "session null for a chat opened here",
            mutated(1, |r| r["result"]["chats"][0]["session"] = Value::Null),
        ),
        (
            "harness null for a chat opened here",
            mutated(1, |r| r["result"]["chats"][0]["harness"] = Value::Null),
        ),
        (
            "opened_here null",
            mutated(1, |r| r["result"]["chats"][0]["opened_here"] = Value::Null),
        ),
        (
            "a role of head",
            mutated(1, |r| r["result"]["chats"][0]["role"] = json!("head")),
        ),
        (
            "a role of null",
            mutated(1, |r| r["result"]["chats"][0]["role"] = Value::Null),
        ),
        (
            "a cursor that is a number",
            mutated(7, |r| r["result"]["next_cursor"] = json!(2)),
        ),
        (
            "caught_up null",
            mutated(1, |r| r["result"]["caught_up"] = Value::Null),
        ),
        (
            "an incarnation that is a number",
            mutated(1, |r| r["result"]["incarnation"] = json!(2)),
        ),
        (
            "an empty agent id",
            mutated(1, |r| r["result"]["chats"][0]["agent_id"] = json!("")),
        ),
        ("not JSON", b"{".to_vec()),
    ];
    let mut cases = cases;
    for member in ["chats", "next_cursor", "caught_up", "incarnation"] {
        cases.push((
            member,
            mutated(1, |r| {
                r["result"].as_object_mut().unwrap().remove(member);
            }),
        ));
    }
    for member in [
        "retired_agent_id",
        "agent_id",
        "opened_here",
        "harness",
        "session",
        "ref_kind",
        "ref",
        "also_held_by",
    ] {
        cases.push((
            member,
            mutated(1, |r| {
                r["result"]["chats"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove(member);
            }),
        ));
    }
    for (rule, bytes) in cases {
        assert!(decode_page(&bytes).is_err(), "{rule}: decoded");
    }
}

/// An unreadable page anywhere makes the whole read unknown: never a list
/// of the pages that did decode.
#[tokio::test]
async fn an_unreadable_second_page_makes_the_read_unknown() {
    let cursor = record(7)["reply"]["result"]["next_cursor"]
        .as_str()
        .unwrap()
        .to_owned();
    let served = Arc::new(Served {
        pages: HashMap::from([
            (None, reply_bytes(7)),
            (
                Some(cursor),
                mutated(8, |r| r["result"]["chats"][0]["origin"] = json!("x")),
            ),
        ]),
    });
    assert!(matches!(served.read().await, Listing::Unknown(_)));
    let refused = Arc::new(Served {
        pages: HashMap::from([(None, reply_bytes(9))]),
    });
    assert!(matches!(refused.read().await, Listing::Unknown(_)));
}
