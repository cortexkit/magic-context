//! A chat a move brings is recorded for its agent at install: a retire of
//! that agent before the chat is ever opened here deletes it, and the
//! chat's first Setup here confirms or corrects the agent.

use std::sync::Arc;

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::Connection;

use super::fixture_tests::{seed_session, store, HARNESS};
use super::support_tests::{Scripted, TestHost};
use crate::agent_data::{install, snapshot};
use crate::retire::rows::{self, Role, Row};
use crate::retire::wire::Resolution;
use crate::retire::{Retire, REPEAT_AFTER};

const AGENT: &str = "agent-moved-then-retired";

fn moved_key() -> SessionRef {
    SessionRef::new("thalamus-harness", HARNESS, "ses_moved_closed")
}

/// Computer A's snapshot of a chat it records for [`AGENT`], installed on a
/// fresh computer B.
fn moved(dir_b: &std::path::Path) -> (Connection, snapshot::Snapshot) {
    let dir_a = tempfile::tempdir().unwrap();
    let mut conn_a = store(dir_a.path());
    let key = moved_key();
    assert!(seed_session(&conn_a, &key.session, HARNESS, 2).is_empty());
    rows::insert(
        &conn_a,
        &Row {
            session: key.clone(),
            agent_id: AGENT.into(),
            role: Role::Delegated,
        },
        1,
    )
    .unwrap();
    let encoded = snapshot::read(&mut conn_a, &key).unwrap();
    assert_eq!(encoded.header.format, snapshot::FORMAT_WITH_AGENT);
    let decoded = snapshot::decode(&encoded.bytes).unwrap();
    assert_eq!(
        decoded.header.agent,
        Some(snapshot::MovedAgent {
            id: AGENT.into(),
            role: "delegated".into()
        })
    );
    let mut conn_b = store(dir_b);
    install::stage(&mut conn_b, &decoded, "cut-move-1").unwrap();
    (conn_b, decoded)
}

fn row(conn: &Connection) -> Option<(String, String, i64)> {
    conn.query_row(
        "SELECT agent_id, state, confirmed FROM session_agent WHERE session = ?1",
        [moved_key().session],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .ok()
}

/// The reviewer's probe, with the desired result.
#[tokio::test(start_paused = true)]
async fn a_moved_chat_retired_before_its_first_setup_here_is_deleted() {
    let dir_b = tempfile::tempdir().unwrap();
    let (conn_b, _) = moved(dir_b.path());
    assert_eq!(row(&conn_b), Some((AGENT.into(), "recorded".into(), 0)));
    let host_b = Arc::new(TestHost::new(conn_b, dir_b.path()));
    let registry = Arc::new(Scripted::default());
    registry.answer(AGENT, [Resolution::Deleted, Resolution::Deleted]);
    let retire = Retire::new(Arc::clone(&registry), Arc::clone(&host_b));
    retire.check().await;
    tokio::time::advance(REPEAT_AFTER).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    retire.step().await;
    let conn_b = host_b.conn.lock().unwrap();
    for (table, column) in [
        ("compartments", "session_id"),
        ("memory_fact_blocks", "source_session_id"),
    ] {
        let left: i64 = conn_b
            .query_row(
                &format!("SELECT count(*) FROM {table} WHERE {column} = ?1"),
                [moved_key().session],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(left, 0, "{table}");
    }
    assert_eq!(row(&conn_b).unwrap().1, "deleted");
}

#[test]
fn the_first_setup_with_the_same_agent_only_confirms_the_moved_row() {
    let dir_b = tempfile::tempdir().unwrap();
    let (conn_b, _) = moved(dir_b.path());
    let setup = Row {
        session: moved_key(),
        agent_id: AGENT.into(),
        role: Role::Delegated,
    };
    assert!(!rows::insert(&conn_b, &setup, 9).unwrap());
    assert_eq!(row(&conn_b), Some((AGENT.into(), "recorded".into(), 1)));
    // Later Setups change nothing.
    assert!(!rows::insert(&conn_b, &setup, 10).unwrap());
    assert_eq!(row(&conn_b), Some((AGENT.into(), "recorded".into(), 1)));
}

#[test]
fn the_first_setup_with_another_agent_corrects_the_moved_row() {
    let dir_b = tempfile::tempdir().unwrap();
    let (conn_b, _) = moved(dir_b.path());
    let setup = Row {
        session: moved_key(),
        agent_id: "agent-stamped".into(),
        role: Role::Head,
    };
    assert!(rows::insert(&conn_b, &setup, 9).unwrap());
    assert_eq!(
        row(&conn_b),
        Some(("agent-stamped".into(), "recorded".into(), 1))
    );
    // Once confirmed, the row is never changed by a Setup again.
    let other = Row {
        agent_id: "agent-third".into(),
        ..setup
    };
    assert!(!rows::insert(&conn_b, &other, 10).unwrap());
    assert_eq!(row(&conn_b).unwrap().0, "agent-stamped");
}

/// A chat the source records no agent for travels as before, in the first
/// format, byte for byte, and installs with no row; a chat being deleted or
/// deleted there names no agent either.
#[test]
fn a_chat_without_a_recorded_agent_travels_in_the_first_format_and_installs_without_a_row() {
    let dir_a = tempfile::tempdir().unwrap();
    let mut conn_a = store(dir_a.path());
    let key = moved_key();
    assert!(seed_session(&conn_a, &key.session, HARNESS, 2).is_empty());
    let plain = snapshot::read(&mut conn_a, &key).unwrap();
    assert_eq!(plain.header.format, snapshot::FORMAT);
    assert!(!String::from_utf8_lossy(&plain.bytes).contains("\"agent\""));
    rows::insert(
        &conn_a,
        &Row {
            session: key.clone(),
            agent_id: AGENT.into(),
            role: Role::Head,
        },
        1,
    )
    .unwrap();
    for state in ["deleting", "deleted"] {
        conn_a
            .execute("UPDATE session_agent SET state = ?1", [state])
            .unwrap();
        let encoded = snapshot::read(&mut conn_a, &key).unwrap();
        assert_eq!(encoded.header.format, snapshot::FORMAT, "{state}");
        assert!(encoded.header.agent.is_none(), "{state}");
    }
    let decoded = snapshot::decode(&plain.bytes).unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let mut conn_b = store(dir_b.path());
    install::stage(&mut conn_b, &decoded, "cut-plain").unwrap();
    assert_eq!(row(&conn_b), None);
}

/// A snapshot whose format and agent member disagree is refused, and so is
/// one that names an empty agent id (installed with no row).
#[test]
fn a_snapshot_whose_format_and_agent_disagree_is_refused_and_an_empty_agent_is_not_recorded() {
    let dir_a = tempfile::tempdir().unwrap();
    let conn_a = store(dir_a.path());
    let key = moved_key();
    assert!(seed_session(&conn_a, &key.session, HARNESS, 1).is_empty());
    let rows_a = snapshot::read_rows_for_tests(&conn_a, &key);
    let with = |format: &str, agent: Option<snapshot::MovedAgent>| -> Vec<u8> {
        let mut encoded = snapshot::encode_with_agent(&key, 114, &rows_a, agent);
        encoded.header.format = format.to_owned();
        snapshot::reencode_for_tests(&encoded.header, &encoded.bytes)
    };
    let agent = || {
        Some(snapshot::MovedAgent {
            id: AGENT.into(),
            role: "head".into(),
        })
    };
    assert!(snapshot::decode(&with(snapshot::FORMAT, agent())).is_err());
    assert!(snapshot::decode(&with(snapshot::FORMAT_WITH_AGENT, None)).is_err());
    let empty = Some(snapshot::MovedAgent {
        id: " ".into(),
        role: "head".into(),
    });
    let decoded = snapshot::decode(&with(snapshot::FORMAT_WITH_AGENT, empty)).unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let mut conn_b = store(dir_b.path());
    install::stage(&mut conn_b, &decoded, "cut-empty").unwrap();
    assert_eq!(row(&conn_b), None);
}
