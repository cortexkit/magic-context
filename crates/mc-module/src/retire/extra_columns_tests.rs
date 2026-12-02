//! Columns a store has that this build does not expect. Earlier plugin
//! versions added columns at open, outside the numbered migrations, that
//! later versions stopped creating, so real stores carry some. They are
//! accepted only in a table where every row of the chat goes, since their
//! text goes with the row; anywhere a row of the chat can stay they leave
//! the chat stored, as does a missing column.

use std::sync::Arc;

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::Connection;

use super::fixture_tests::{dump_without_retire, seed_session, store, GONE, HARNESS, OTHER};
use super::support_tests::{complete, keep_state, opened, Listed, TestHost};
use crate::retire::decide::{unknown_tables, unknown_tables_in, STORE_NOT_KNOWN};
use crate::retire::tables::{all_rows_go, ChatRows, Scope, DELETED, DELETED_ELSEWHERE};
use crate::retire::{Retire, REPEAT_AFTER};

const RUNNER: &str = "thalamus";
const RETIRED: &str = "agent-retired";

/// The seven columns a real store's `session_meta` carries from earlier
/// plugin versions and a fresh store of this build does not.
const OLD_SESSION_META_COLUMNS: &str = "
    ALTER TABLE session_meta ADD COLUMN last_emergency_drop_through_tag INTEGER;
    ALTER TABLE session_meta ADD COLUMN nudge_45 INTEGER DEFAULT 0;
    ALTER TABLE session_meta ADD COLUMN nudge_55 INTEGER DEFAULT 0;
    ALTER TABLE session_meta ADD COLUMN nudge_65 INTEGER DEFAULT 0;
    ALTER TABLE session_meta ADD COLUMN times_65_reached INTEGER DEFAULT 0;
    ALTER TABLE session_meta ADD COLUMN todo_sticky_message_id TEXT;
    ALTER TABLE session_meta ADD COLUMN todo_sticky_text TEXT;";

type Tested = Arc<Retire<Arc<Listed>, Arc<TestHost>>>;

/// A store holding [`GONE`] and [`OTHER`] after `change`, with a list
/// naming [`GONE`] retired.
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

/// Two reads a minute apart: what a delete needs.
async fn two_reads(retire: &Tested) {
    retire.check().await;
    tokio::time::advance(REPEAT_AFTER).await;
    retire.check().await;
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

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

/// The real shape: `session_meta` with the seven old columns, the chat's
/// row holding text in one of them. The store is known, the chat is
/// deleted, its `session_meta` row goes with the old columns' text, and
/// another chat's row stays as it was.
#[tokio::test(start_paused = true)]
async fn extra_columns_in_a_table_whose_rows_go_whole_go_with_the_rows() {
    let dir = tempfile::tempdir().unwrap();
    let (retire, host) = fixture(dir.path(), OLD_SESSION_META_COLUMNS);
    {
        let conn = host.conn.lock().unwrap();
        let written = conn
            .execute(
                "UPDATE session_meta SET todo_sticky_text = 'OLD-COLUMN-TEXT ' || session_id,
                                         todo_sticky_message_id = 'msg-old', nudge_45 = 1",
                [],
            )
            .unwrap();
        assert!(written >= 2, "both chats have a session_meta row");
        assert_eq!(unknown_tables(&conn).unwrap(), Vec::<String>::new());
    }
    let other_before = {
        let conn = host.conn.lock().unwrap();
        conn.query_row(
            "SELECT todo_sticky_text FROM session_meta WHERE session_id = ?1",
            [OTHER],
            |row| row.get::<_, String>(0),
        )
        .unwrap()
    };
    two_reads(&retire).await;
    assert_eq!(state(&host, GONE).as_deref(), Some("deleted"));
    let conn = host.conn.lock().unwrap();
    assert_eq!(
        count(
            &conn,
            &format!("SELECT count(*) FROM session_meta WHERE session_id = '{GONE}'")
        ),
        0
    );
    assert_eq!(
        count(
            &conn,
            &format!(
                "SELECT count(*) FROM session_meta WHERE todo_sticky_text = 'OLD-COLUMN-TEXT {GONE}'"
            )
        ),
        0
    );
    let other_after: String = conn
        .query_row(
            "SELECT todo_sticky_text FROM session_meta WHERE session_id = ?1",
            [OTHER],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(other_after, other_before);
}

/// A table whose rows go whole but that lacks a column this build expects
/// is not known: the chat stays stored and nothing changes.
#[tokio::test(start_paused = true)]
async fn a_table_whose_rows_go_whole_missing_a_column_leaves_the_chat_stored() {
    let dir = tempfile::tempdir().unwrap();
    let (retire, host) = fixture(
        dir.path(),
        "ALTER TABLE session_render_cache DROP COLUMN value",
    );
    assert!(all_rows_go("context", "session_render_cache"));
    assert_eq!(
        unknown_tables(&host.conn.lock().unwrap()).unwrap(),
        ["session_render_cache"]
    );
    let before = dump_without_retire(&host.conn.lock().unwrap());
    two_reads(&retire).await;
    assert_eq!(
        state(&host, GONE),
        Some(format!("left_stored:{STORE_NOT_KNOWN}"))
    );
    assert_eq!(dump_without_retire(&host.conn.lock().unwrap()), before);
}

/// A column this build does not expect, in a table where a row of the chat
/// can stay (kept, cleared, partly deleted, the retire's own, unrelated),
/// could keep the chat's text: the chat stays stored and nothing changes.
#[tokio::test(start_paused = true)]
async fn an_extra_column_where_a_row_of_the_chat_can_stay_leaves_the_chat_stored() {
    for (table, change) in [
        ("memories", "ALTER TABLE memories ADD COLUMN quoted TEXT"),
        (
            "memory_history",
            "ALTER TABLE memory_history ADD COLUMN quoted TEXT",
        ),
        ("notes", "ALTER TABLE notes ADD COLUMN quoted TEXT"),
        (
            "retire_chats",
            "ALTER TABLE retire_chats ADD COLUMN quoted TEXT",
        ),
        (
            "dream_locks",
            "ALTER TABLE dream_locks ADD COLUMN quoted TEXT",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (retire, host) = fixture(dir.path(), change);
        assert!(!all_rows_go("context", table), "{table}");
        assert_eq!(
            unknown_tables(&host.conn.lock().unwrap()).unwrap(),
            [table],
            "{table}"
        );
        let before = dump_without_retire(&host.conn.lock().unwrap());
        two_reads(&retire).await;
        assert_eq!(
            state(&host, GONE),
            Some(format!("left_stored:{STORE_NOT_KNOWN}")),
            "{table}"
        );
        assert_eq!(
            dump_without_retire(&host.conn.lock().unwrap()),
            before,
            "{table}"
        );
    }
}

/// In `sessions.db` the same rule: a column added to `sessions` (every row
/// of the chat goes) is accepted; one added to `state_texts` (a text
/// another chat refers to stays) is not.
#[test]
fn the_session_store_follows_the_same_rule() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    drop(crate::store::Store::open(&path).unwrap());
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("ALTER TABLE sessions ADD COLUMN quoted TEXT")
        .unwrap();
    assert_eq!(
        unknown_tables_in(&conn, "sessions").unwrap(),
        Vec::<String>::new()
    );
    conn.execute_batch("ALTER TABLE state_texts ADD COLUMN quoted TEXT")
        .unwrap();
    assert_eq!(
        unknown_tables_in(&conn, "sessions").unwrap(),
        ["state_texts"]
    );
}

/// Every table of the inventory's `deleted` class states whether every row
/// of the chat goes, exactly once, so a table added later has to declare
/// it; and a table whose rows are chosen by a condition never says every
/// row goes, since the rows the condition leaves out stay.
#[test]
fn every_deleted_table_states_whether_every_row_of_the_chat_goes() {
    let inventory = crate::retire::decide::SCHEMA_INVENTORY;
    let mut problems = Vec::new();
    for line in inventory.lines().filter(|line| !line.starts_with('#')) {
        let mut fields = line.split(' ');
        let (Some(store), Some(table), Some("deleted")) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let in_list =
            usize::from(store == "context" && DELETED.iter().any(|one| one.name == table));
        let elsewhere = DELETED_ELSEWHERE
            .iter()
            .filter(|(s, t, _)| *s == store && *t == table)
            .count();
        if in_list + elsewhere != 1 {
            problems.push(format!(
                "{store}.{table}: declared {} times",
                in_list + elsewhere
            ));
        }
    }
    for (store, table, _) in DELETED_ELSEWHERE {
        let listed = inventory
            .lines()
            .any(|line| line.starts_with(&format!("{store} {table} deleted ")));
        if !listed || (*store == "context" && DELETED.iter().any(|one| one.name == *table)) {
            problems.push(format!(
                "{store}.{table}: declared outside the inventory's deleted class or twice"
            ));
        }
    }
    for one in DELETED {
        if matches!(one.scope, Scope::Harness(filter) if !filter.is_empty())
            && one.rows == ChatRows::AllGo
        {
            problems.push(format!(
                "{}: a conditional scope declared as every row going",
                one.name
            ));
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
    assert!(!all_rows_go("context", "notes"));
    assert!(!all_rows_go("sessions", "state_texts"));
    assert!(all_rows_go("context", "session_meta"));
}

/// Every trigger of this build's store, including the retire's fence
/// triggers (which drop writes to a chat being deleted), names only
/// columns its tables have here: each is compiled by preparing a statement
/// that fires it. With every expected column required, an extra column can
/// not break a trigger that fires inside the delete.
#[test]
fn every_trigger_compiles_against_the_inventorys_columns() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    crate::context_migrations::retire_114::create_fence(&conn).unwrap();
    conn.execute_batch(OLD_SESSION_META_COLUMNS).unwrap();
    let tables: Vec<String> = conn
        .prepare(
            "SELECT DISTINCT tbl_name FROM sqlite_schema WHERE type = 'trigger' ORDER BY tbl_name",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert!(!tables.is_empty());
    let mut problems = Vec::new();
    for table in tables {
        let columns: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info(?1)")
            .unwrap()
            .query_map([&table], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let quoted = format!("\"{table}\"");
        let list = columns
            .iter()
            .map(|column| format!("\"{column}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let mut statements = vec![
            format!("DELETE FROM {quoted} WHERE 0"),
            format!("INSERT INTO {quoted} ({list}) SELECT {list} FROM {quoted} WHERE 0"),
        ];
        for column in &columns {
            statements.push(format!(
                "UPDATE {quoted} SET \"{column}\" = \"{column}\" WHERE 0"
            ));
        }
        for sql in statements {
            if let Err(error) = conn.prepare(&sql) {
                problems.push(format!("{sql}: {error}"));
            }
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
}
