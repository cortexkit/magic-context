//! A trigger this build does not create makes a store "not fully known":
//! it fires inside the delete and may copy a chat's text into a row that
//! stays, or stop the delete half way. A view is accepted: it holds no rows
//! and the delete writes none.

use std::sync::Arc;

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::Connection;

use super::fixture_tests::{dump_without_retire, seed_session, store, GONE, HARNESS, OTHER};
use super::support_tests::{complete, keep_state, opened, Listed, TestHost};
use crate::retire::decide::{trigger_entry, unknown_tables, unknown_tables_in, STORE_NOT_KNOWN};
use crate::retire::{Retire, REPEAT_AFTER};

const RUNNER: &str = "thalamus";
const RETIRED: &str = "agent-retired";

type Tested = Arc<Retire<Arc<Listed>, Arc<TestHost>>>;

fn fixture(dir: &std::path::Path, change: &str) -> (Tested, Arc<TestHost>) {
    let conn = store(dir);
    assert!(seed_session(&conn, GONE, HARNESS, 2).is_empty());
    assert!(seed_session(&conn, OTHER, HARNESS, 2).is_empty());
    conn.execute_batch(change).unwrap();
    let host = Arc::new(TestHost::new(conn, dir));
    keep_state(&host.store, &SessionRef::new(RUNNER, HARNESS, GONE));
    keep_state(&host.store, &SessionRef::new(RUNNER, HARNESS, OTHER));
    let listed = Listed::with([complete(
        vec![opened(RETIRED, RETIRED, HARNESS, GONE)],
        true,
    )]);
    (Retire::new(listed, Arc::clone(&host)), host)
}

fn state(host: &TestHost, session: &str) -> Option<String> {
    host.conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT state || COALESCE(':' || reason, '') FROM retire_chats WHERE session = ?1",
            [session],
            |row| row.get(0),
        )
        .ok()
}

/// A trigger that copies each deleted summary into a table whose rows stay,
/// beside a view: the trigger makes the store not known, the view does not,
/// and the chat is left stored with nothing removed and nothing copied.
#[tokio::test(start_paused = true)]
async fn an_unknown_trigger_leaves_the_chat_stored_before_any_row_goes() {
    let dir = tempfile::tempdir().unwrap();
    let (retire, host) = fixture(
        dir.path(),
        "CREATE TRIGGER r7_copy AFTER DELETE ON compartments BEGIN
             INSERT OR REPLACE INTO schema_migrations_meta (key, value) VALUES ('r7-copy-' || OLD.id, OLD.content);
         END;
         CREATE VIEW r7_view AS SELECT session_id, content FROM compartments;",
    );
    let not_known = unknown_tables(&host.conn.lock().unwrap()).unwrap();
    assert_eq!(not_known, ["trigger r7_copy on compartments"]);
    assert_eq!(
        trigger_entry(&not_known[0]),
        Some(("r7_copy", "compartments"))
    );
    let before = dump_without_retire(&host.conn.lock().unwrap());
    retire.check().await;
    tokio::time::advance(REPEAT_AFTER).await;
    retire.check().await;
    assert_eq!(
        state(&host, GONE),
        Some(format!("left_stored:{STORE_NOT_KNOWN}"))
    );
    let conn = host.conn.lock().unwrap();
    assert_eq!(dump_without_retire(&conn), before);
    let copies: i64 = conn
        .query_row(
            "SELECT count(*) FROM schema_migrations_meta WHERE key LIKE 'r7-copy-%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(copies, 0);
}

/// A trigger of a known name on another table is not the build's trigger.
#[test]
fn a_known_trigger_name_on_another_table_is_not_known() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    assert_eq!(unknown_tables(&conn).unwrap(), Vec::<String>::new());
    let (name, table): (String, String) = conn
        .query_row(
            "SELECT name, tbl_name FROM sqlite_schema WHERE type = 'trigger' ORDER BY name LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_ne!(table, "notes");
    conn.execute_batch(&format!(
        "DROP TRIGGER \"{name}\"; CREATE TRIGGER \"{name}\" AFTER INSERT ON notes BEGIN SELECT 1; END;"
    ))
    .unwrap();
    assert_eq!(
        unknown_tables(&conn).unwrap(),
        [format!("trigger {name} on notes")]
    );
}

/// An unknown trigger in `sessions.db` is found the same way.
#[test]
fn an_unknown_trigger_in_the_session_store_is_found() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    drop(crate::store::Store::open(&path).unwrap());
    let conn = Connection::open(&path).unwrap();
    assert_eq!(
        unknown_tables_in(&conn, "sessions").unwrap(),
        Vec::<String>::new()
    );
    conn.execute_batch(
        "CREATE TRIGGER keep_texts BEFORE DELETE ON state_texts BEGIN SELECT 1; END;",
    )
    .unwrap();
    assert_eq!(
        unknown_tables_in(&conn, "sessions").unwrap(),
        ["trigger keep_texts on state_texts"]
    );
}
