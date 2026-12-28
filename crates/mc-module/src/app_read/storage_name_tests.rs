//! The apps' reads of a chat that switched harness, beside its twin.

use super::tests::{fixture, key, replica};
use super::*;
use crate::base_joined_tests::storage_name_chat_tests::{entries, without_clock, Twins, LEFT, NOW};

fn replica_of(db: &crate::context_db::ContextDb) -> Replica {
    let conn = Connection::open_with_flags(&db.path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let mut replica = replica(Some(conn));
    // The chat's messages are known from `mc.db` only.
    let snapshot = replica.snapshots.get_mut(&key()).unwrap();
    snapshot.messages.clear();
    replica
}

#[test]
fn the_apps_read_a_chat_that_switched_harness_as_its_twin() {
    assert_eq!((key().harness.as_str(), key().session.as_str()), NOW);
    let twins = Twins::new();
    twins
        .each(|conn| crate::search::messages::index(conn, NOW.0, NOW.1, &entries(1..=70)).unwrap());
    let read = |db: &crate::context_db::ContextDb| -> Vec<Value> {
        let mut replica = replica_of(db);
        let mut out = Vec::new();
        let mut p = json!({"query":"zirconium","scope":{"session":key()},"sources":["message"]});
        let first = replica.read("context.search", &p).unwrap();
        assert_eq!(first["hits"].as_array().unwrap().len(), 50);
        assert!(first["hits"][0]["at_ms"].as_i64().unwrap() > 0);
        p["cursor"] = first["next_cursor"].clone();
        let second = replica.read("context.search", &p).unwrap();
        assert_eq!(second["hits"].as_array().unwrap().len(), 20);
        out.extend([without_clock(first), without_clock(second)]);
        let states = replica
            .read(
                "context.states",
                &json!({"session": key(), "message_ids": ["m5", "m60", "unknown"]}),
            )
            .unwrap();
        out.push(without_clock(states));
        let mut snapshot = fixture();
        snapshot.messages.clear();
        replica.enrich(&mut snapshot);
        assert_eq!(snapshot.compartments.len(), 2);
        for summary in &snapshot.compartments {
            let times = replica.times_of(&key(), &snapshot.messages, summary);
            assert!(times.iter().all(Option::is_some), "{times:?}");
            out.push(json!(times));
        }
        out
    };
    let moved = read(&twins.moved);
    assert_eq!(moved, read(&twins.plain));
    assert!(!format!("{moved:?}").contains(LEFT.1));
}

/// What the apps read of the chat [`NOW`]'s messages: one page of search hits,
/// the states of the messages `asked`, and the times of its summaries.
pub(crate) fn app_answers(db: &crate::context_db::ContextDb, asked: &[String]) -> Vec<Value> {
    let mut replica = replica_of(db);
    let mut snapshot = fixture();
    snapshot.messages.clear();
    replica.enrich(&mut snapshot);
    let times: Vec<_> = snapshot
        .compartments
        .iter()
        .map(|summary| replica.times_of(&key(), &snapshot.messages, summary))
        .collect();
    // The states name the summary that covers a message.
    replica.snapshots.get_mut(&key()).unwrap().compartments = snapshot.compartments;
    let read = |replica: &mut Replica, op: &str, p: Value| {
        without_clock(
            replica
                .read(op, &p)
                .unwrap_or_else(|error| panic!("{op}: {error:?}")),
        )
    };
    let hits = read(
        &mut replica,
        "context.search",
        json!({"query":"zirconium","scope":{"session":key()},"sources":["message"]}),
    );
    let states = read(
        &mut replica,
        "context.states",
        json!({"session": key(), "message_ids": asked}),
    );
    vec![hits, states, json!(times)]
}
