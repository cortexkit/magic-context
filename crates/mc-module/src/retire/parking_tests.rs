//! A delete that keeps failing is parked, and what parking leaves alone.

use std::sync::Arc;

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::{params, Connection};

use super::fixture_tests::{seed_session, store, AGENT, GONE, HARNESS};
use super::support_tests::{keep_state, nothing_listed, TestHost};
use crate::retire::rows;
use crate::retire::Retire;

/// A chat whose delete was decided and cannot finish: every delete of its
/// summaries is refused. The refusing trigger is a temporary one, on the
/// connection the delete runs on: a trigger stored in the file is one the
/// build does not know, and would stop the delete before it starts.
fn stuck(dir: &std::path::Path) -> Arc<TestHost> {
    let conn = store(dir);
    assert!(seed_session(&conn, GONE, HARNESS, 2).is_empty());
    assert!(rows::begin_delete(&conn, GONE, AGENT, 1).unwrap());
    conn.execute_batch(
        "CREATE TEMP TRIGGER stuck BEFORE DELETE ON compartments BEGIN SELECT RAISE(ABORT, 'refused'); END;",
    )
    .unwrap();
    let host = Arc::new(TestHost::new(conn, dir));
    keep_state(&host.store, &SessionRef::new("thalamus", HARNESS, GONE));
    host
}

fn state(conn: &Connection) -> (String, i64) {
    conn.query_row(
        "SELECT state, attempts FROM retire_chats WHERE session = ?1",
        [GONE],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

/// A start of the module: a new retire's first round.
async fn start(host: &Arc<TestHost>) {
    Retire::new(nothing_listed(), Arc::clone(host))
        .check()
        .await;
}

/// Every attempt counts, in a running module as at a start, and the third
/// parks the delete. The fence comes down at that moment, not at the next
/// start, and the chat stays closed.
#[tokio::test(start_paused = true)]
async fn a_delete_that_fails_three_times_in_total_is_parked_and_its_fence_comes_down() {
    let dir = tempfile::tempdir().unwrap();
    let host = stuck(dir.path());
    start(&host).await;
    assert_eq!(state(&host.conn.lock().unwrap()), ("deleting".into(), 1));
    let retire = Retire::new(nothing_listed(), Arc::clone(&host));
    tokio::time::advance(std::time::Duration::from_secs(61)).await;
    retire.check().await;
    assert_eq!(state(&host.conn.lock().unwrap()), ("deleting".into(), 2));
    tokio::time::advance(std::time::Duration::from_secs(601)).await;
    retire.check().await;
    {
        let conn = host.conn.lock().unwrap();
        assert_eq!(state(&conn), ("parked".into(), 3));
        assert_eq!(
            crate::context_migrations::retire_114::missing_fence(&conn)
                .unwrap()
                .len(),
            crate::context_migrations::retire_114::triggers().len(),
            "the fence is down once the delete is parked"
        );
    }
    assert!(host.gate.retired(GONE).is_some());
    // A parked delete is not tried again, and its chat id stays closed.
    start(&host).await;
    let conn = host.conn.lock().unwrap();
    assert_eq!(state(&conn), ("parked".into(), 3));
    assert!(rows::closed_chat(&conn, GONE).unwrap());
    assert_eq!(
        rows::closed(&conn).unwrap(),
        [(GONE.into(), "parked".into())]
    );
}

/// A failure counts whatever its error says: an error that changes from
/// one attempt to the next (a pid, a path) must not keep a delete going.
#[tokio::test]
async fn a_failure_with_another_error_still_counts() {
    let dir = tempfile::tempdir().unwrap();
    let host = stuck(dir.path());
    start(&host).await;
    start(&host).await;
    assert_eq!(state(&host.conn.lock().unwrap()), ("deleting".into(), 2));
    host.conn
        .lock()
        .unwrap()
        .execute_batch(
            "DROP TRIGGER temp.stuck;
             CREATE TEMP TRIGGER stuck BEFORE DELETE ON memory_observations BEGIN SELECT RAISE(ABORT, 'refused elsewhere'); END;",
        )
        .unwrap();
    start(&host).await;
    assert_eq!(state(&host.conn.lock().unwrap()), ("parked".into(), 3));
}

/// In a running module a failed delete is tried again a minute after the
/// first failure and ten after the second, not at every round.
#[tokio::test(start_paused = true)]
async fn in_process_retries_wait_a_minute_then_ten() {
    let dir = tempfile::tempdir().unwrap();
    let host = stuck(dir.path());
    let retire = Retire::new(nothing_listed(), Arc::clone(&host));
    retire.check().await;
    retire.check().await;
    assert_eq!(state(&host.conn.lock().unwrap()).1, 1);
    tokio::time::advance(std::time::Duration::from_secs(59)).await;
    retire.check().await;
    assert_eq!(state(&host.conn.lock().unwrap()).1, 1);
    tokio::time::advance(std::time::Duration::from_secs(2)).await;
    retire.check().await;
    assert_eq!(state(&host.conn.lock().unwrap()).1, 2);
    tokio::time::advance(std::time::Duration::from_secs(540)).await;
    retire.check().await;
    assert_eq!(state(&host.conn.lock().unwrap()), ("deleting".into(), 2));
    tokio::time::advance(std::time::Duration::from_secs(61)).await;
    retire.check().await;
    assert_eq!(state(&host.conn.lock().unwrap()), ("parked".into(), 3));
}

/// Once parked, a delete no longer holds the fence up and no longer makes
/// nightly runs be discarded.
#[tokio::test]
async fn a_parked_delete_leaves_the_nightly_tasks_and_the_fence_alone() {
    let dir = tempfile::tempdir().unwrap();
    let host = stuck(dir.path());
    for _ in 0..3 {
        start(&host).await;
    }
    let mut conn = host.conn.lock().unwrap();
    assert_eq!(state(&conn).0, "parked");
    assert_eq!(
        crate::context_migrations::retire_114::settle(&mut conn).unwrap(),
        crate::context_migrations::retire_114::Fence::Dropped
    );
    crate::retire::fence::mark_run(&conn, 9_001).unwrap();
    assert_eq!(
        crate::retire::fence::chat_closed_since(&conn, 9_001).unwrap(),
        None
    );
}

/// Old stores hold message index rows with no chat id or no message id
/// while the rowid map is not filled in. Neither stops a delete: the first
/// is no chat's and stays, the second is the chat's and goes.
#[test]
fn index_rows_without_a_chat_or_message_id_do_not_stop_a_delete() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    assert!(seed_session(&conn, GONE, HARNESS, 2).is_empty());
    conn.execute_batch(
        "UPDATE message_fts_rowid_map_backfill_state SET completed = 0;
         INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content)
             VALUES (NULL, 90, 'msg-90', 'user', 'no chat');",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content)
             VALUES (?1, 91, NULL, 'user', 'no message id')",
        params![GONE],
    )
    .unwrap();
    crate::retire::delete::delete_session(
        &mut conn,
        super::fixture_tests::everything(HARNESS, GONE),
    )
    .unwrap();
    let left: Vec<(Option<String>, String)> = conn
        .prepare("SELECT session_id, content FROM message_history_fts ORDER BY rowid")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert!(
        left.iter()
            .all(|(session, _)| session.as_deref() != Some(GONE)),
        "{left:?}"
    );
    assert!(left.contains(&(None, "no chat".into())), "{left:?}");
}
