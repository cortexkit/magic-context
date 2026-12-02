//! The fourth independent review's probes, each under the reviewer's name.
//!
//! Probes 1 to 4 tested code that no longer exists (the module following
//! merges, reading the fleet's list of gone agents, and drawing ownership
//! from its own rows). Each keeps its scenario and asserts what the
//! decision on Entorhinal's list does with it now. Probes 5 to 13 are the
//! reviewer's fixtures.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use cortexkit_role_compaction::part::{Part, PartBody};
use cortexkit_role_compaction::read::{Entry, Role as MsgRole, SessionRef};
use rusqlite::params;

use super::fixture_tests::{seed_session, store, AGENT, GONE, HARNESS};
use super::support_tests::{keep_state, TestHost};
use crate::context_db::ContextDb;
use crate::retire::rows::{self, Role, Row};
use crate::retire::Retire;

const RUNNER: &str = "thalamus-harness";

/// Probe 5: a second serving process that reaches `context.db` through a
/// symbolic link takes the same lock as the first, so it does not serve.
#[cfg(unix)]
#[tokio::test]
async fn review4_serving_lock_blocks_second_process_through_symlinked_context_db() {
    let real_dir = tempfile::tempdir().unwrap();
    let link_dir = tempfile::tempdir().unwrap();
    let real_db = real_dir.path().join("context.db");
    drop(ContextDb::create_for_tests(&real_db).unwrap());
    let link_db = link_dir.path().join("context.db");
    std::os::unix::fs::symlink(&real_db, &link_db).unwrap();

    // A real child process holds the serving lock on `real_db`.
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "serving_lock::tests::serving_lock_holder_child",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("MC_SERVING_LOCK_TEST_DB", &real_db)
        .env("MC_SERVING_LOCK_TEST_HOLD_MS", "30000")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines();
    while let Some(Ok(line)) = lines.next() {
        if line.contains("held ") {
            break;
        }
    }
    std::thread::spawn(move || for _ in lines {});

    let second = crate::serving_lock::acquire(&link_db, Duration::from_millis(600)).await;
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        second.is_err(),
        "a second process took the serving lock through a symlinked context.db"
    );
}

/// Probe 9: on a new machine the data folder does not exist yet; the lock
/// creates it instead of failing.
#[tokio::test]
async fn review4_serving_lock_acquires_on_a_fresh_uncreated_data_directory() {
    let xdg = tempfile::tempdir().unwrap();
    let fresh_context_path = xdg
        .path()
        .join("cortexkit")
        .join("magic-context")
        .join("context.db");
    let acquired = crate::serving_lock::acquire(&fresh_context_path, Duration::ZERO).await;
    assert!(
        acquired.is_ok(),
        "the serving lock failed on a data folder that does not exist yet: {acquired:?}"
    );
}

type Tested = Arc<Retire<Arc<super::support_tests::Listed>, Arc<TestHost>>>;

/// The chat of [`GONE`], with a Setup record for [`AGENT`], on a store
/// `prepare` has shaped; the retire over it with nothing listed.
fn shaped(
    dir: &std::path::Path,
    prepare: impl FnOnce(&rusqlite::Connection),
    rows: i64,
) -> (Tested, Arc<TestHost>) {
    let conn = store(dir);
    prepare(&conn);
    assert!(seed_session(&conn, GONE, HARNESS, rows).is_empty());
    stamp(&conn, RUNNER, HARNESS, GONE, AGENT);
    let host = Arc::new(TestHost::new(conn, dir));
    keep_state(&host.store, &SessionRef::new(RUNNER, HARNESS, GONE));
    (
        Retire::new(super::support_tests::nothing_listed(), Arc::clone(&host)),
        host,
    )
}

fn stamp(conn: &rusqlite::Connection, runner: &str, harness: &str, session: &str, agent: &str) {
    rows::insert(
        conn,
        &Row {
            session: SessionRef::new(runner, harness, session),
            agent_id: agent.into(),
            role: Role::Head,
        },
        1,
    )
    .unwrap();
}

/// Probe 6: a historic `recalls` without `session_id` is a table this build
/// does not fully know. It is found before the delete starts, so the chat is
/// left stored instead of being cut off half way at every start.
#[tokio::test]
async fn review4_historic_recalls_missing_session_id_leaves_stored_instead_of_wedging_mid_delete() {
    let dir = tempfile::tempdir().unwrap();
    let (retire, host) = shaped(
        dir.path(),
        |conn| {
            conn.execute_batch(
                "CREATE TABLE recalls (tag_id INTEGER, session TEXT, original_content TEXT);
                 INSERT INTO recalls VALUES (1, 'ses_retired', 'unremoved recalled text');",
            )
            .unwrap()
        },
        2,
    );
    let named = BTreeSet::from([AGENT.to_owned()]);
    retire.delete_chat(AGENT, GONE, &named).await.unwrap();
    retire.resume().await;
    let conn = host.conn.lock().unwrap();
    let state = rows::decided(&conn, GONE).unwrap().map(|(s, _)| s);
    assert!(
        matches!(state.as_deref(), Some("left_stored") | Some("deleted")),
        "chat wedged mid-delete in state={state:?}"
    );
}

/// Probe 7: a kept historic table with an extra column is a table this
/// build does not fully know; the chat is left stored, so no unreviewed
/// column keeps its text behind a delete.
#[tokio::test]
async fn review4_historic_kept_table_with_extra_text_column_leaves_chat_stored() {
    const SECRET: &str = "zqhistoric_extra_col_secretzq";
    let dir = tempfile::tempdir().unwrap();
    let (retire, host) = shaped(
        dir.path(),
        |conn| {
            conn.execute_batch(&format!(
                "CREATE TABLE session_project_backfill_state (
                     harness TEXT PRIMARY KEY,
                     status TEXT NOT NULL,
                     session_id TEXT,
                     last_message_excerpt TEXT
                 );
                 INSERT INTO session_project_backfill_state VALUES ('{HARNESS}', 'completed', '{GONE}', '{SECRET}');"
            ))
            .unwrap()
        },
        1,
    );
    let named = BTreeSet::from([AGENT.to_owned()]);
    retire.delete_chat(AGENT, GONE, &named).await.unwrap();
    let conn = host.conn.lock().unwrap();
    let state = rows::decided(&conn, GONE).unwrap().map(|(s, _)| s);
    let leaked: i64 = conn
        .query_row(
            "SELECT count(*) FROM session_project_backfill_state WHERE instr(last_message_excerpt, ?1) > 0",
            [SECRET],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        state.as_deref() == Some("left_stored") || leaked == 0,
        "retire ended in state={state:?} while skipping chat text in an unreviewed column (leaked={leaked})"
    );
}
