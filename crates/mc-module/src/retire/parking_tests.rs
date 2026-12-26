//! A delete that keeps failing is parked, and what parking leaves alone.

use std::sync::Arc;
use std::time::Duration;

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::{params, Connection};
use tokio::time::Instant;

use super::fixture_tests::{seed_session, store, AGENT, GONE, HARNESS, OTHER};
use super::support_tests::{complete, keep_state, nothing_listed, opened, Listed, TestHost};
use crate::retire::{rows, Retire, ATTEMPT_RETRY, REPEAT_AFTER};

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

/// An erase takes a parked delete up again. Until it ends, a late write must
/// not put a row of the chat back, so the fence stands again as well.
#[test]
fn a_parked_delete_that_is_taken_up_again_has_its_fence() {
    use crate::context_migrations::retire_114::{missing_fence, triggers};

    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    assert!(rows::begin_delete(&conn, GONE, AGENT, 1).unwrap());
    assert!(rows::park(&mut conn, GONE, 2).unwrap());
    assert_eq!(missing_fence(&conn).unwrap().len(), triggers().len());
    assert_eq!(
        rows::unpark(&mut conn, GONE, 3).unwrap().as_deref(),
        Some(AGENT)
    );
    assert_eq!(state(&conn).0, "deleting");
    assert!(missing_fence(&conn).unwrap().is_empty());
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

async fn timer_round(retire: &Arc<Retire<Arc<Listed>, Arc<TestHost>>>, due: Instant) {
    assert_eq!(*retire.timer.lock().unwrap(), Some(due));
    tokio::time::timeout_at(due + Duration::from_secs(1), retire.wake.notified())
        .await
        .expect("the armed timer did not wake the round");
    assert_eq!(Instant::now(), due);
    retire.step().await;
}

#[tokio::test(start_paused = true)]
async fn a_displaced_delete_retry_is_rearmed_when_the_cadence_round_runs() {
    let dir = tempfile::tempdir().unwrap();
    let host = stuck(dir.path());
    let empty = complete(Vec::new(), true);
    let other = complete(vec![opened(AGENT, AGENT, HARNESS, OTHER)], true);
    let list = Listed::with([empty.clone(), other, empty]);
    let retire = Retire::new(Arc::clone(&list), Arc::clone(&host));
    let start = Instant::now();
    retire.check().await;
    assert_eq!(state(&host.conn.lock().unwrap()), ("deleting".into(), 1));

    // The second failure arms a ten-minute retry, then the new sighting
    // in the same round replaces it with a minute's cadence.
    let first_retry = start + ATTEMPT_RETRY[0];
    timer_round(&retire, first_retry).await;
    assert_eq!(state(&host.conn.lock().unwrap()), ("deleting".into(), 2));
    let retry = first_retry + ATTEMPT_RETRY[1];
    assert_eq!(retire.next_attempt.lock().unwrap()[GONE], retry);

    // The next list is empty, so this round must leave only the pending
    // delete's retry. It must not try the delete ahead of that deadline.
    timer_round(&retire, first_retry + REPEAT_AFTER).await;
    assert_eq!(state(&host.conn.lock().unwrap()), ("deleting".into(), 2));
    assert!(retire.sightings.lock().unwrap().is_empty());
    assert_eq!(list.reads(), 3);
    host.conn
        .lock()
        .unwrap()
        .execute_batch("DROP TRIGGER temp.stuck")
        .unwrap();

    timer_round(&retire, retry).await;
    assert_eq!(state(&host.conn.lock().unwrap()).0, "deleted");
    assert_eq!(list.reads(), 4);
    assert_eq!(*retire.timer.lock().unwrap(), None);
    if tokio::time::timeout(Duration::from_secs(1), retire.wake.notified())
        .await
        .is_ok()
    {
        retire.step().await;
    }
    assert_eq!(list.reads(), 4, "the rearmed retry ran more than once");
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
