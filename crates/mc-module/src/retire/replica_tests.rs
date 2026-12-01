//! Copies of a retired chat's observations held for memory sharing, from
//! the independent review's probe (which asserted that they survived).

use rusqlite::{params, Connection};
use serde_json::json;

use super::fixture_tests::{everything, store, HARNESS};
use crate::retire::delete::delete_session;

const GONE: &str = "ses_outbox_gone";

/// An observation of the chat that was shared, its outbox row in `state`
/// with its snapshot frozen, and an arrival passed over for it.
fn shared(conn: &Connection, state: &str) -> (i64, i64) {
    conn.execute(
        "INSERT INTO memory_observations (content, session_id, agent_id, created_at, global_id)
         VALUES ('secret observation text', ?1, 'agent-1', 1, 'store.o1')",
        [GONE],
    )
    .unwrap();
    let local_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO replica_ids (kind, global_id, local_id, subject)
         VALUES ('observation', 'store.o1', ?1, 'memory.observation.all')",
        [local_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO replica_passed (global_id, seq, revision, body) VALUES ('store.o1', 1, 1, ?1)",
        [json!({
            "kind": "observation", "global_id": "store.o1", "revision": 1,
            "base_revision": 0, "change": "create",
            "writer": {"box_id": "box", "store_id": "store", "actor": "ck-mc", "dreamer_epoch": null},
            "snapshot": {"content": "secret observation text", "agent_id": "agent-1"}
        })
        .to_string()],
    )
    .unwrap();
    let outbox_id: i64 = conn
        .query_row(
            "SELECT id FROM replica_outbox WHERE kind = 'observation' AND local_id = ?1",
            [local_id],
            |row| row.get(0),
        )
        .unwrap();
    crate::replica::publish::freeze(conn, outbox_id, "observation", local_id, "store").unwrap();
    conn.execute(
        "UPDATE replica_outbox SET state = ?2 WHERE id = ?1",
        params![outbox_id, state],
    )
    .unwrap();
    (local_id, outbox_id)
}

fn holds_text(conn: &Connection) -> Vec<String> {
    let mut found = Vec::new();
    for (table, column) in [("replica_outbox", "frozen"), ("replica_passed", "body")] {
        let n: i64 = conn
            .query_row(
                &format!(
                    "SELECT count(*) FROM {table} WHERE {column} LIKE '%secret observation text%'"
                ),
                [],
                |row| row.get(0),
            )
            .unwrap();
        if n > 0 {
            found.push(format!("{table}.{column}"));
        }
    }
    found
}

#[test]
fn a_published_snapshot_and_a_passed_arrival_of_a_deleted_observation_are_cleared() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    shared(&conn, "published");
    delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
    assert_eq!(holds_text(&conn), Vec::<String>::new());
    // The tombstone that tells the other computers is still queued.
    let tombstones: i64 = conn
        .query_row(
            "SELECT count(*) FROM replica_outbox WHERE global_id = 'store.o1' AND change = 'delete'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tombstones, 1);
}

/// A snapshot being sent keeps its text until the send settles, because a
/// resend needs it; the settle clears it.
#[test]
fn a_snapshot_being_sent_is_cleared_when_its_send_settles() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    let (_, outbox_id) = shared(&conn, "sending");
    delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
    assert_eq!(holds_text(&conn), ["replica_outbox.frozen"]);
    crate::replica::publish::settle_sent_for_tests(&mut conn, outbox_id, 7);
    assert_eq!(holds_text(&conn), Vec::<String>::new());
}
