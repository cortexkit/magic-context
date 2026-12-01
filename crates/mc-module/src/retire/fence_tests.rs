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
    conn.query_row(&format!("SELECT count(*) FROM \"{table}\""), [], |row| {
        row.get(0)
    })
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
    assert!(
        rows::begin_delete(&conn, &SessionRef::new(RUNNER, HARNESS, GONE), AGENT, 2, 5).unwrap()
    );
    let mut written = 0;
    for (table, ..) in FENCED {
        if seed_row(&conn, table, GONE, HARNESS, 900).is_ok() {
            written += 1;
        }
    }
    assert!(written > 40, "{written}");
    assert_eq!(
        totals(&conn),
        before,
        "a write reached a chat being deleted"
    );
    assert!(fenced_writes(&conn) > 0);
    // Deleted, while the fence stands (until the next start): a job that
    // started before the delete still finds its writes dropped.
    rows::finish_delete(&conn, &SessionRef::new(RUNNER, HARNESS, GONE), AGENT, 6).unwrap();
    seed_row(&conn, "compartments", GONE, HARNESS, 901).unwrap();
    assert_eq!(totals(&conn), before, "a late write reached a deleted chat");
    // The next start drops the fence: the chat is served as a new chat and
    // its writes land.
    let mut conn = conn;
    assert_eq!(
        crate::context_migrations::retire_114::settle(&mut conn).unwrap(),
        crate::context_migrations::retire_114::Fence::Dropped
    );
    seed_row(&conn, "compartments", GONE, HARNESS, 902).unwrap();
    assert_eq!(
        count(&conn, "compartments"),
        before.iter().find(|(t, _)| t == "compartments").unwrap().1 + 1
    );
}

/// The fence is created in the transaction that marks the first chat
/// `deleting`, kept by a start while a delete is unfinished (and restored
/// when a trigger is missing), and dropped by a start with none.
#[test]
fn the_fence_comes_with_the_first_delete_and_goes_at_a_start_with_none_unfinished() {
    use crate::context_migrations::retire_114::{missing_fence, settle, triggers, Fence};
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    record(&conn, RUNNER, HARNESS, AGENT);
    assert_eq!(missing_fence(&conn).unwrap(), triggers());
    // A failed state change creates nothing.
    assert!(!rows::begin_delete(
        &conn,
        &SessionRef::new(RUNNER, HARNESS, "absent"),
        AGENT,
        2,
        5
    )
    .unwrap());
    assert_eq!(missing_fence(&conn).unwrap(), triggers());
    let key = SessionRef::new(RUNNER, HARNESS, GONE);
    assert!(rows::begin_delete(&conn, &key, AGENT, 2, 5).unwrap());
    assert!(missing_fence(&conn).unwrap().is_empty());
    // A restored store lost a trigger while the delete is unfinished.
    conn.execute_batch("DROP TRIGGER retire_fence_tags")
        .unwrap();
    assert_eq!(settle(&mut conn).unwrap(), Fence::Kept);
    assert!(missing_fence(&conn).unwrap().is_empty());
    rows::finish_delete(&conn, &key, AGENT, 6).unwrap();
    assert_eq!(settle(&mut conn).unwrap(), Fence::Dropped);
    assert_eq!(missing_fence(&conn).unwrap(), triggers());
}

/// Another connection with a statement prepared before the fence existed
/// is fenced on its next write (SQLite prepares it again); a reader inside
/// a read transaction across the creation is unaffected; and a `VACUUM
/// INTO` copy of a fenced store opens and is fenced too.
#[test]
fn other_connections_and_a_vacuum_copy_see_the_fence() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let conn = store(dir.path());
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    record(&conn, RUNNER, HARNESS, AGENT);
    let writer = Connection::open(&path).unwrap();
    let insert = "INSERT INTO tags (session_id, harness, message_id, type, tag_number, byte_size)
                  VALUES (?1, ?2, ?3, 'message', ?4, 1)";
    writer
        .prepare_cached(insert)
        .unwrap()
        .execute(rusqlite::params![GONE, HARNESS, "before", 1])
        .unwrap();
    let reader = Connection::open(&path).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let seen: i64 = reader
        .query_row(
            "SELECT count(*) FROM tags WHERE session_id = ?1",
            [GONE],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        rows::begin_delete(&conn, &SessionRef::new(RUNNER, HARNESS, GONE), AGENT, 2, 5).unwrap()
    );
    let again: i64 = reader
        .query_row(
            "SELECT count(*) FROM tags WHERE session_id = ?1",
            [GONE],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(seen, again);
    reader.execute_batch("COMMIT").unwrap();
    writer
        .prepare_cached(insert)
        .unwrap()
        .execute(rusqlite::params![GONE, HARNESS, "after", 2])
        .unwrap();
    let tags: i64 = conn
        .query_row(
            "SELECT count(*) FROM tags WHERE session_id = ?1",
            [GONE],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tags, 1, "the cached statement wrote past the fence");
    let copy = dir.path().join("copy.db");
    conn.execute("VACUUM INTO ?1", [copy.to_str().unwrap()])
        .unwrap();
    drop(crate::context_db::ContextDb::open(&copy).unwrap());
    let copied = Connection::open(&copy).unwrap();
    seed_row(&copied, "tags", GONE, HARNESS, 3).unwrap();
    let tags: i64 = copied
        .query_row(
            "SELECT count(*) FROM tags WHERE session_id = ?1",
            [GONE],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tags, 1);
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
    assert!(
        rows::begin_delete(&conn, &SessionRef::new(RUNNER, HARNESS, GONE), AGENT, 0, 5).unwrap()
    );
    let mut written = 0;
    for (table, ..) in FENCED {
        let before = count(&conn, table);
        if seed_row(&conn, table, GONE, HARNESS, 900).is_ok() {
            assert_eq!(
                count(&conn, table),
                before + 1,
                "{table}: the live chat's write was dropped"
            );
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
    assert!(
        rows::begin_delete(&conn, &SessionRef::new(RUNNER, HARNESS, GONE), AGENT, 2, 5).unwrap()
    );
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
            rows::state(&conn, &SessionRef::new(RUNNER, HARNESS, GONE))
                .unwrap()
                .as_deref(),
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
    assert_eq!(
        gate.held_sessions(),
        Some(vec![(HARNESS.into(), GONE.into())])
    );
    // A move check ignores it.
    assert!(gate.check_moves_any_runner(HARNESS, GONE).is_ok());
    gate.release_deleting(&chat);
    assert!(gate.check(&chat).is_ok());
    assert_eq!(gate.held_sessions(), Some(vec![]));
}

/// The nightly reflection read a chat's summary events before a retire and
/// writes what it learned after: its write gate drops the learning once the
/// chat is being deleted or its events are gone, and keeps one about events
/// a chat wrote after it was deleted and started again.
#[test]
fn the_nightly_reflection_drops_a_learning_whose_chat_left_recorded_since_it_read() {
    use crate::retire::fence::events_live;
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    record(&conn, RUNNER, HARNESS, AGENT);
    seed_row(&conn, "compartment_events", GONE, HARNESS, 1).unwrap();
    let event: i64 = conn
        .query_row(
            "SELECT id FROM compartment_events WHERE session_id = ?1",
            [GONE],
            |row| row.get(0),
        )
        .unwrap();
    // Read while recorded: live.
    assert!(events_live(&conn, &[event]).unwrap());
    // The retire starts: the learning is dropped.
    let key = SessionRef::new(RUNNER, HARNESS, GONE);
    assert!(rows::begin_delete(&conn, &key, AGENT, 2, 5).unwrap());
    assert!(!events_live(&conn, &[event]).unwrap());
    // The events are deleted and the chat marked deleted: still dropped.
    conn.execute("DELETE FROM compartment_events WHERE id = ?1", [event])
        .unwrap();
    rows::finish_delete(&conn, &key, AGENT, 6).unwrap();
    assert!(!events_live(&conn, &[event]).unwrap());
    // After the next start drops the fence, the chat started again as a
    // new chat: its new events count.
    let mut conn = conn;
    crate::context_migrations::retire_114::settle(&mut conn).unwrap();
    seed_row(&conn, "compartment_events", GONE, HARNESS, 2).unwrap();
    let fresh: i64 = conn
        .query_row(
            "SELECT id FROM compartment_events WHERE session_id = ?1",
            [GONE],
            |row| row.get(0),
        )
        .unwrap();
    assert!(events_live(&conn, &[fresh]).unwrap());
}

/// Primer promotion reads no candidate of a chat being deleted, so nothing
/// of it becomes project property during the delete.
#[test]
fn primer_promotion_reads_no_candidate_of_a_chat_being_deleted() {
    use crate::dreamer::tasks::refresh_primers::promote::candidates_for_promotion;
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    record(&conn, RUNNER, HARNESS, AGENT);
    seed_row(&conn, "primer_candidates", GONE, HARNESS, 1).unwrap();
    conn.execute(
        "UPDATE primer_candidates SET source_message_time = 1000",
        [],
    )
    .unwrap();
    let project = super::fixture_tests::PROJECT;
    assert_eq!(
        candidates_for_promotion(&conn, project, 1000)
            .unwrap()
            .len(),
        1
    );
    let key = SessionRef::new(RUNNER, HARNESS, GONE);
    assert!(rows::begin_delete(&conn, &key, AGENT, 2, 5).unwrap());
    assert!(candidates_for_promotion(&conn, project, 1000)
        .unwrap()
        .is_empty());
}
