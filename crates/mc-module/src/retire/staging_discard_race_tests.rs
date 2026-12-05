use rusqlite::{params, Connection};
use serde_json::{json, Value};

use super::fixture_tests::{everything, store, AGENT, HARNESS};
use crate::move_batches::{batch_bounds, discard_staging, record, Plan, BEFORE_DISCARD_TAKEOVER};
use crate::move_in::{runner_progress_key, tests::exit_after_phase};
use crate::retire::{
    deciding::{mark, ToMark},
    delete::delete_session,
    Done,
};

const CHAT: &str = "probe-chat";
const TEXT: &str = "probe-only-in-staged-batch-7f3c19";

fn chat() -> ToMark {
    ToMark {
        session: CHAT.to_owned(),
        agent: AGENT.to_owned(),
        named: [AGENT.to_owned()].into_iter().collect(),
        holders: vec![],
    }
}

fn plan(dest: &str, body: &str) -> Plan {
    let plan = Plan::default();
    plan.guard(&[CHAT, dest]);
    plan.phase("test/note");
    plan.execute(
        "INSERT INTO notes(session_id,harness,content,created_at,updated_at) VALUES (?1,?2,?3,1,1)",
        params![CHAT, HARNESS, body],
    )
    .unwrap();
    plan
}

fn progress(dest: &str) -> Value {
    json!({"target":{"runner":"runner", "harness":HARNESS,"session":dest}})
}

fn count_batches(conn: &Connection, key: &str) -> i64 {
    let (low, high) = batch_bounds(key);
    conn.query_row(
        "SELECT count(*) FROM schema_migrations_meta WHERE key>=?1 AND key<?2",
        params![low, high],
        |row| row.get(0),
    )
    .unwrap()
}

fn occurrences(path: &std::path::Path, marker: &str) -> usize {
    std::fs::read(path)
        .unwrap()
        .windows(marker.len())
        .filter(|bytes| *bytes == marker.as_bytes())
        .count()
}

/// Stop before a name-changing move takes its hold, then decide its chat.
fn parked_name_changing_stage_then_decided(dir: &std::path::Path) -> (Connection, String) {
    let mut conn = store(dir);
    conn.execute("INSERT INTO notes(session_id,harness,content,created_at,updated_at) VALUES (?1,?2,'existing',1,1)", params![CHAT, HARNESS]).unwrap();
    let key = runner_progress_key(HARNESS, CHAT);
    exit_after_phase("stage/batch");
    assert_eq!(
        plan("probe-destination", TEXT)
            .stage_guarded(&mut conn, &key, progress("probe-destination"), &|_| {
                panic!("parked before activation")
            })
            .unwrap_err(),
        "simulated process exit after commit"
    );
    assert_eq!(count_batches(&conn, &key), 1);
    assert_eq!(
        mark(&mut conn, vec![chat()], &[], None, 1).unwrap()[0].1,
        Done::Deleted
    );
    (conn, key)
}

/// A mover that passed the earlier admission check may take over while
/// the retire is reading the stage. If that mover stops, the retire still
/// has to remove the stage and its text before completing the delete.
#[test]
fn r1_retire_leaves_scratch_when_a_mover_discard_takes_it_over_between_its_read_and_takeover() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let (mut conn, key) = parked_name_changing_stage_then_decided(dir.path());
    let other_key = key.clone();
    let other_path = path.clone();
    BEFORE_DISCARD_TAKEOVER.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || {
            let mut other = Connection::open(other_path).unwrap();
            exit_after_phase("stage/discard/takeover");
            assert_eq!(
                discard_staging(&mut other, &other_key, None).unwrap_err(),
                "simulated process exit after commit"
            );
        }))
    });
    delete_session(&mut conn, everything(HARNESS, CHAT)).unwrap();
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    let left_record = record(&conn, &key).unwrap();
    let left_batches = count_batches(&conn, &key);
    let left_text = occurrences(&path, TEXT);
    eprintln!(
        "R1 after completed retire: record={} batches={left_batches} text_occurrences={left_text}",
        left_record.is_some()
    );
    assert!(
        left_record.is_none() && left_batches == 0 && left_text == 0,
        "R1: deleted chat still has scratch: record={} batches={left_batches} text={left_text}",
        left_record.is_some()
    );
}

/// A mover discarding after the retire decides must overwrite the batch:
/// the retire can no longer reach bytes the mover has already freed.
#[test]
fn r2_a_mover_discard_after_the_decision_frees_retired_text_without_secure_delete() {
    for race in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.db");
        let (mut conn, key) = parked_name_changing_stage_then_decided(dir.path());
        if race {
            let mut other = Connection::open(&path).unwrap();
            let secure: i64 = other
                .pragma_query_value(None, "secure_delete", |row| row.get(0))
                .unwrap();
            eprintln!("R2 mover connection secure_delete={secure}");
            assert!(discard_staging(&mut other, &key, None).unwrap() > 0);
        }
        delete_session(&mut conn, everything(HARNESS, CHAT)).unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        assert!(record(&conn, &key).unwrap().is_none());
        assert_eq!(count_batches(&conn, &key), 0);
        let left = occurrences(&path, TEXT);
        eprintln!("R2 race={race}: text occurrences after retire {left}");
        assert_eq!(left, 0, "R2 race={race}: retired text left in the file");
    }
}

fn unlink_progress(conn: &Connection, key: &str) -> Value {
    let prepared = record(conn, key).unwrap().unwrap();
    assert_eq!(
        conn.execute("DELETE FROM schema_migrations_meta WHERE key=?1", [key])
            .unwrap(),
        1
    );
    prepared
}

#[test]
fn retire_overwrites_orphan_batches_of_only_the_closed_chat() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let (mut conn, key) = parked_name_changing_stage_then_decided(dir.path());
    unlink_progress(&conn, &key);
    let neighbour = batch_bounds(&runner_progress_key(HARNESS, "probe-chat:nearby")).0;
    conn.execute(
        "INSERT INTO schema_migrations_meta VALUES (?1,'nearby batch')",
        [&neighbour],
    )
    .unwrap();
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    assert!(occurrences(&path, TEXT) > 0);
    let removed = delete_session(&mut conn, everything(HARNESS, CHAT)).unwrap();
    assert_eq!(removed.orphan_move_batches, 1);
    assert_eq!(count_batches(&conn, &key), 0);
    assert_eq!(
        conn.query_row(
            "SELECT value FROM schema_migrations_meta WHERE key=?1",
            [&neighbour],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        "nearby batch"
    );
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    assert_eq!(occurrences(&path, TEXT), 0);
}

#[test]
fn orphan_batches_of_an_open_chat_are_not_erased() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    let key = runner_progress_key(HARNESS, CHAT);
    conn.execute(
        "INSERT INTO schema_migrations_meta VALUES (?1,?2)",
        params![batch_bounds(&key).0, TEXT],
    )
    .unwrap();
    let removed = crate::retire::move_records::remove_staging(
        &mut conn,
        CHAT,
        &[HARNESS.to_owned()].into_iter().collect(),
    )
    .unwrap();
    assert_eq!(removed.orphan_batches, 0);
    assert_eq!(count_batches(&conn, &key), 1);
}

#[tokio::test(start_paused = true)]
async fn restart_finds_the_source_harness_when_only_orphan_batches_remain() {
    use super::support_tests::{nothing_listed, TestHost};
    use crate::{
        retire::{rows, Retire},
        test_log::logged_async,
    };
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let (conn, key) = parked_name_changing_stage_then_decided(dir.path());
    unlink_progress(&conn, &key);
    let host = Arc::new(TestHost::new(conn, dir.path()));
    let retire = Retire::new(nothing_listed(), Arc::clone(&host));
    let (_, logs) = logged_async(retire.check()).await;
    let conn = host.conn.lock().unwrap();
    assert_eq!(rows::decided(&conn, CHAT).unwrap().unwrap().0, "deleted");
    assert_eq!(count_batches(&conn, &key), 0);
    assert_eq!(
        logs.matches("overwrote prepared move batches with no progress record for the closed chat")
            .count(),
        1,
        "{logs}"
    );
    assert!(logs.contains("orphan_move_batches=1"), "{logs}");
    assert!(
        !logs.contains(TEXT),
        "the warning must not include the batch body"
    );
}

#[test]
fn a_record_appearing_at_orphan_erase_is_discarded_as_a_preparation() {
    use crate::retire::move_records::BEFORE_ORPHAN_BATCH_ERASE;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let (mut conn, key) = parked_name_changing_stage_then_decided(dir.path());
    let prepared = unlink_progress(&conn, &key);
    let another = key.clone();
    BEFORE_ORPHAN_BATCH_ERASE.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || {
            Connection::open(path)
                .unwrap()
                .execute(
                    "INSERT INTO schema_migrations_meta VALUES (?1,?2)",
                    params![another, prepared.to_string()],
                )
                .unwrap();
        }));
    });
    let removed = delete_session(&mut conn, everything(HARNESS, CHAT)).unwrap();
    assert_eq!(
        removed.orphan_move_batches, 0,
        "the writer must check for the new record before erasing its batches"
    );
    assert!(record(&conn, &key).unwrap().is_none());
    assert_eq!(count_batches(&conn, &key), 0);
}

#[test]
fn a_delete_retries_later_if_three_stage_takeovers_interrupt_its_cleanup() {
    use std::{cell::Cell, path::PathBuf, rc::Rc};

    fn race(path: PathBuf, key: String, attempts: Rc<Cell<usize>>) {
        BEFORE_DISCARD_TAKEOVER.with_borrow_mut(|hook| {
            *hook = Some(Box::new(move || {
                let mut other = Connection::open(&path).unwrap();
                exit_after_phase("stage/discard/takeover");
                assert_eq!(
                    discard_staging(&mut other, &key, None).unwrap_err(),
                    "simulated process exit after commit"
                );
                attempts.set(attempts.get() + 1);
                if attempts.get() < 4 {
                    race(path, key, attempts);
                }
            }));
        });
    }

    let dir = tempfile::tempdir().unwrap();
    let (mut conn, key) = parked_name_changing_stage_then_decided(dir.path());
    let attempts = Rc::new(Cell::new(0));
    race(dir.path().join("context.db"), key.clone(), attempts.clone());
    let error = delete_session(&mut conn, everything(HARNESS, CHAT)).unwrap_err();
    BEFORE_DISCARD_TAKEOVER.with_borrow_mut(Option::take);
    assert_eq!(attempts.get(), 3);
    assert!(
        error.contains("remain after three cleanup passes"),
        "{error}"
    );
    assert_eq!(count_batches(&conn, &key), 1);
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM notes WHERE session_id=?1",
            [CHAT],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    delete_session(&mut conn, everything(HARNESS, CHAT)).unwrap();
    assert!(record(&conn, &key).unwrap().is_none());
    assert_eq!(count_batches(&conn, &key), 0);
}
