//! The fence: while a chat is being deleted nothing writes or serves for it,
//! and a chat that shares its id stays untouched.

use std::sync::Arc;

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::Connection;

use super::fixture_tests::{seed_row, seed_session, store, GONE, HARNESS};
use super::support_tests::{keep_state, Scripted, TestHost};
use crate::context_migrations::retire_114::FENCED;
use crate::retire::rows::{self, Role, Row};
use crate::retire::wire::Resolution;
use crate::retire::{Retire, REPEAT_AFTER};

const AGENT: &str = "agent-retired";
const RUNNER: &str = "thalamus-harness";

fn record(conn: &Connection, runner: &str, harness: &str, agent: &str) {
    rows::insert(
        conn,
        &Row {
            session: SessionRef::new(runner, harness, GONE),
            agent_id: agent.into(),
            role: Role::Head,
        },
        1,
    )
    .unwrap();
}

/// Every row of `table`, of any chat.
fn count(conn: &Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT count(*) FROM \"{table}\""), [], |row| row.get(0))
        .unwrap()
}

fn fenced_writes(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT COALESCE(SUM(fenced_writes), 0) FROM session_agent WHERE session = ?1",
        [GONE],
        |row| row.get(0),
    )
    .unwrap()
}

/// Every table with a fence: a row written for the chat while it is being
/// deleted (reaching every row) is dropped, and the drop is counted. This is
/// the forced interleaving: in a real delete the Gate and the awaited tasks
/// stop every writer first.
#[test]
fn every_fenced_table_drops_and_counts_a_late_write_for_a_chat_being_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    record(&conn, RUNNER, HARNESS, AGENT);
    // A publication of the chat, so rows found through it can be fenced.
    super::fixture_tests::seed_publication(&conn, GONE, HARNESS, &format!("pub-{GONE}"));
    let totals = |conn: &Connection| -> Vec<(String, i64)> {
        FENCED
            .iter()
            .map(|(table, ..)| ((*table).to_owned(), count(conn, table)))
            .collect()
    };
    let before = totals(&conn);
    assert!(rows::begin_delete(&conn, &SessionRef::new(RUNNER, HARNESS, GONE), AGENT, 2, 5).unwrap());
    let mut written = 0;
    for (table, ..) in FENCED {
        if seed_row(&conn, table, GONE, HARNESS, 900).is_ok() {
            written += 1;
        }
    }
    assert!(written > 40, "{written}");
    assert_eq!(totals(&conn), before, "a write reached a chat being deleted");
    assert!(fenced_writes(&conn) > 0);
    // Once deleted, the chat is served again as a new chat and its writes land.
    rows::finish_delete(&conn, &SessionRef::new(RUNNER, HARNESS, GONE), AGENT, 6).unwrap();
    seed_row(&conn, "compartments", GONE, HARNESS, 901).unwrap();
    assert_eq!(count(&conn, "compartments"), before.iter().find(|(t, _)| t == "compartments").unwrap().1 + 1);
}

/// Chat A under runner 1 is being deleted; a live chat with the same harness
/// and id under runner 2 shares every `context.db` row keyed by them, so the
/// delete reaches only A's own state and the fence drops none of the live
/// chat's writes.
#[test]
fn a_live_chat_with_the_same_harness_and_id_under_another_runner_keeps_every_write() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    record(&conn, RUNNER, HARNESS, AGENT);
    record(&conn, "broca", HARNESS, "agent-live");
    assert!(rows::begin_delete(&conn, &SessionRef::new(RUNNER, HARNESS, GONE), AGENT, 0, 5).unwrap());
    let mut written = 0;
    for (table, ..) in FENCED {
        let before = count(&conn, table);
        if seed_row(&conn, table, GONE, HARNESS, 900).is_ok() {
            assert_eq!(count(&conn, table), before + 1, "{table}: the live chat's write was dropped");
            written += 1;
        }
    }
    assert!(written > 40, "{written}");
    // Its observations name its own agent and land.
    conn.execute(
        "INSERT INTO memory_observations (content, session_id, agent_id, created_at) VALUES ('live', ?1, 'agent-live', 1)",
        [GONE],
    )
    .unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM memory_observations WHERE session_id = ?1 AND agent_id = 'agent-live'",
            [GONE],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    assert_eq!(fenced_writes(&conn), 0);
}

/// The message indexer checks the fence itself: the full-text table cannot
/// carry a trigger.
#[test]
fn the_message_indexer_writes_no_text_for_a_chat_being_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    record(&conn, RUNNER, HARNESS, AGENT);
    assert!(rows::begin_delete(&conn, &SessionRef::new(RUNNER, HARNESS, GONE), AGENT, 2, 5).unwrap());
    use cortexkit_role_compaction::part::{Part, PartBody};
    use cortexkit_role_compaction::read::{Entry, Role as Speaker};
    let entries = vec![Entry::new(
        1,
        "m-1".to_owned(),
        Speaker::User,
        1,
        vec![Part::new(
            "p1".to_owned(),
            PartBody::Text {
                text: "a secret line".to_owned().into(),
            },
        )],
    )];
    crate::search::messages::index(&mut conn, HARNESS, GONE, &entries).unwrap();
    let texts: i64 = conn
        .query_row(
            "SELECT count(*) FROM message_history_fts WHERE session_id = ?1",
            [GONE],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(texts, 0);
    assert!(fenced_writes(&conn) > 0);
}

/// Through the whole check: a write that lands between `deleting` and the
/// end of the wait (an in-flight job) is dropped and counted, and a delete
/// with no such writer counts none, so the trigger is only a backstop.
#[tokio::test(start_paused = true)]
async fn the_fence_is_a_backstop_that_fires_only_for_a_forced_late_write() {
    for late in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let conn = store(dir.path());
        assert!(seed_session(&conn, GONE, HARNESS, 2).is_empty());
        record(&conn, RUNNER, HARNESS, AGENT);
        let host = Arc::new(TestHost::new(conn, dir.path()));
        keep_state(&host.store, &SessionRef::new(RUNNER, HARNESS, GONE));
        if late {
            *host.on_stop.lock().unwrap() = Some(Box::new(|conn: &Connection| {
                // Late writes of a summary and a notice still in flight.
                seed_row(conn, "compartments", GONE, HARNESS, 77).unwrap();
                seed_row(conn, "tags", GONE, HARNESS, 77).unwrap();
            }));
        }
        let registry = Arc::new(Scripted::default());
        registry.answer(AGENT, [Resolution::Deleted]);
        let retire = Retire::new(Arc::clone(&registry), Arc::clone(&host));
        retire.check().await;
        tokio::time::advance(REPEAT_AFTER).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        retire.step().await;
        let conn = host.conn.lock().unwrap();
        assert_eq!(count(&conn, "compartments"), 0, "late: {late}");
        assert_eq!(count(&conn, "tags"), 0, "late: {late}");
        assert_eq!(fenced_writes(&conn) > 0, late);
        assert_eq!(
            rows::state(&conn, &SessionRef::new(RUNNER, HARNESS, GONE)).unwrap().as_deref(),
            Some("deleted")
        );
    }
}

/// While a chat is being deleted every surface is refused through the move
/// Gate, with the retryable code a move uses and a detail that says why;
/// once deleted, the chat is served again (as a new chat).
#[test]
fn the_gate_refuses_a_chat_being_deleted_with_the_retryable_code() {
    let gate = crate::agent_data::gate::Gate::default();
    let chat = SessionRef::new(RUNNER, HARNESS, GONE);
    let live = SessionRef::new("broca", HARNESS, GONE);
    gate.hold_deleting(&chat, false);
    let refused = gate.check(&chat).unwrap_err();
    assert_eq!(refused.code, crate::agent_data::gate::SESSION_MOVING);
    assert!(refused.deleting);
    assert_eq!(refused.detail, Some(serde_json::json!({"deleting": true})));
    // Another runner's chat with the same harness and id shares the rows the
    // delete leaves alone: it is served, and so are reads naming no runner.
    assert!(gate.check(&live).is_ok());
    assert!(gate.check_any_runner(HARNESS, GONE).is_ok());
    assert_eq!(gate.held_sessions(), Some(vec![]));
    gate.hold_deleting(&chat, true);
    assert!(gate.check_any_runner(HARNESS, GONE).is_err());
    assert_eq!(gate.held_sessions(), Some(vec![(HARNESS.into(), GONE.into())]));
    // A move check ignores it.
    assert!(gate.check_moves_any_runner(HARNESS, GONE).is_ok());
    gate.release_deleting(&chat);
    assert!(gate.check(&chat).is_ok());
    assert_eq!(gate.held_sessions(), Some(vec![]));
}
