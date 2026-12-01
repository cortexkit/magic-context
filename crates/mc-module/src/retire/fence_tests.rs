//! The fence: while a chat id is being deleted nothing writes or serves for
//! it, and other chat ids are untouched.

use std::sync::Arc;

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::Connection;

use super::fixture_tests::{seed_row, seed_session, store, GONE, HARNESS};
use super::support_tests::{keep_state, TestHost};
use crate::context_migrations::retire_114::FENCED;
use crate::retire::rows::{self, Role, Row};
use crate::retire::Retire;

/// The retired agent: the agent the fixture's observations name.
const AGENT: &str = super::fixture_tests::AGENT;
const RUNNER: &str = "thalamus-harness";
/// A chat id no retire touches.
const LIVE: &str = "ses_live";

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
        "SELECT COALESCE(SUM(fenced_writes), 0) FROM retire_chats WHERE session = ?1",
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
    assert!(rows::begin_delete(&conn, GONE, AGENT, 5).unwrap());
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
    rows::finish_delete(&conn, GONE, 6).unwrap();
    seed_row(&conn, "compartments", GONE, HARNESS, 901).unwrap();
    assert_eq!(totals(&conn), before, "a late write reached a deleted chat");
    // The next start drops the fence; from then on the move Gate alone keeps
    // the closed chat id from being served (no writer reaches it).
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
    // A chat id already deleted is not marked again, and nothing is
    // created.
    conn.execute(
        "INSERT INTO retire_chats (session, agent_id, state, state_at) VALUES ('decided', ?1, 'deleted', 4)",
        [AGENT],
    )
    .unwrap();
    assert!(!rows::begin_delete(&conn, "decided", AGENT, 5).unwrap());
    assert_eq!(missing_fence(&conn).unwrap(), triggers());
    // One left stored before may be decided again: a later read can find
    // every condition of its delete met.
    rows::leave_stored(&conn, GONE, AGENT, "store_not_known", 4).unwrap();
    assert!(rows::begin_delete(&conn, GONE, AGENT, 5).unwrap());
    assert!(missing_fence(&conn).unwrap().is_empty());
    // A restored store lost a trigger while the delete is unfinished.
    conn.execute_batch("DROP TRIGGER retire_fence_tags")
        .unwrap();
    assert_eq!(settle(&mut conn).unwrap(), Fence::Kept);
    assert!(missing_fence(&conn).unwrap().is_empty());
    rows::finish_delete(&conn, GONE, 6).unwrap();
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
    assert!(rows::begin_delete(&conn, GONE, AGENT, 5).unwrap());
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

/// While one chat id is being deleted, another chat id writes every kind of
/// row and none of its writes is dropped.
#[test]
fn another_chat_ids_writes_land_while_a_chat_id_is_being_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    record(&conn, RUNNER, HARNESS, AGENT);
    super::fixture_tests::seed_publication(&conn, LIVE, HARNESS, &format!("pub-{LIVE}"));
    assert!(rows::begin_delete(&conn, GONE, AGENT, 5).unwrap());
    let mut written = 0;
    for (table, ..) in FENCED {
        let before = count(&conn, table);
        if seed_row(&conn, table, LIVE, HARNESS, 900).is_ok() {
            assert_eq!(
                count(&conn, table),
                before + 1,
                "{table}: the live chat's write was dropped"
            );
            written += 1;
        }
    }
    assert!(written > 40, "{written}");
    assert_eq!(fenced_writes(&conn), 0);
}

/// The message indexer checks the fence itself: the full-text table cannot
/// carry a trigger.
#[test]
fn the_message_indexer_writes_no_text_for_a_chat_being_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    record(&conn, RUNNER, HARNESS, AGENT);
    assert!(rows::begin_delete(&conn, GONE, AGENT, 5).unwrap());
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

/// Through the whole delete: a write that lands between `deleting` and the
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
        let retire = Retire::new(super::support_tests::nothing_listed(), Arc::clone(&host));
        super::support_tests::delete_recorded(&retire, AGENT).await;
        let conn = host.conn.lock().unwrap();
        assert_eq!(count(&conn, "compartments"), 0, "late: {late}");
        assert_eq!(count(&conn, "tags"), 0, "late: {late}");
        assert_eq!(fenced_writes(&conn) > 0, late);
        assert_eq!(
            rows::decided(&conn, GONE)
                .unwrap()
                .map(|(state, _)| state)
                .as_deref(),
            Some("deleted")
        );
    }
}

/// A retire holds a chat id under every runner and harness. While it
/// decides, every surface is refused with the retryable code a move uses;
/// from `deleting` on, with the code of a chat moved away, naming the
/// retire. A chat left stored is served again; a deleted one never is.
#[test]
fn the_gate_holds_a_chat_id_under_every_runner_and_harness() {
    use crate::agent_data::gate::{Gate, Retired, SESSION_MOVED, SESSION_MOVING};
    let gate = Gate::default();
    let chat = SessionRef::new(RUNNER, HARNESS, GONE);
    let other_runner = SessionRef::new("broca", "opencode", GONE);
    assert!(gate.try_hold_deciding(GONE));
    for key in [&chat, &other_runner] {
        let refused = gate.check(key).unwrap_err();
        assert_eq!(refused.code, SESSION_MOVING);
        assert!(refused.retired);
        assert_eq!(
            refused.detail,
            Some(serde_json::json!({"retired": "deciding"}))
        );
    }
    assert!(gate.check_any_runner("opencode", GONE).is_err());
    assert_eq!(
        gate.held_sessions(),
        Some(vec![(String::new(), GONE.into())])
    );
    // Left stored: served again.
    gate.release_retired(GONE);
    assert!(gate.check(&chat).is_ok());
    assert_eq!(gate.held_sessions(), Some(vec![]));
    // Deleted: closed for ever; a release does not open it.
    gate.hold_retired(GONE, Retired::Deleted);
    gate.release_retired(GONE);
    let refused = gate.check(&other_runner).unwrap_err();
    assert_eq!(refused.code, SESSION_MOVED);
    assert_eq!(
        refused.detail,
        Some(serde_json::json!({"retired": "deleted"}))
    );
    // A move check ignores retire holds.
    assert!(gate.check_moves_session(GONE).is_ok());
}

/// A move's prepare claims the chat id before it reads anything: a retire
/// cannot start on a claimed chat id, and a move cannot claim one a retire
/// holds. The claim ends with the prepare.
#[test]
fn a_move_claim_and_a_retire_hold_exclude_each_other() {
    use crate::agent_data::gate::{Gate, Retired};
    let gate = Gate::default();
    let claim = gate.claim_for_move(GONE).unwrap();
    assert!(!gate.try_hold_deciding(GONE));
    assert!(gate.check(&SessionRef::new(RUNNER, HARNESS, GONE)).is_ok());
    drop(claim);
    assert!(gate.try_hold_deciding(GONE));
    assert!(gate.claim_for_move(GONE).is_err());
    gate.hold_retired(GONE, Retired::Deleting);
    assert!(gate.claim_for_move(GONE).is_err());
}

/// A nightly run that started before a retire closed a chat id, and writes
/// after it, has its whole result discarded by the write gate; a run that
/// started after the retire writes.
#[test]
fn the_nightly_write_gate_discards_a_run_that_started_before_a_chat_was_deleted() {
    use crate::retire::fence::{chat_closed_since, mark_run};
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    rows::leave_stored(&conn, "kept", AGENT, "store_not_known", 1).unwrap();
    mark_run(&conn, 9_001).unwrap();
    // A chat left stored is not a reason to discard.
    assert_eq!(chat_closed_since(&conn, 9_001).unwrap(), None);
    assert!(rows::begin_delete(&conn, GONE, AGENT, 5).unwrap());
    assert!(chat_closed_since(&conn, 9_001).unwrap().is_some());
    rows::finish_delete(&conn, GONE, 6).unwrap();
    assert!(chat_closed_since(&conn, 9_001).unwrap().is_some());
    mark_run(&conn, 9_002).unwrap();
    assert_eq!(chat_closed_since(&conn, 9_002).unwrap(), None);
}
