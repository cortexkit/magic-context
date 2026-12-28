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
/// can stay (kept, cleared, partly deleted, edited for other chats by the
/// scrub, the retire's own, unrelated), could keep the chat's text: the
/// chat stays stored and nothing changes.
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
        // Tables whose rows of other chats the scrub edits.
        (
            "memory_stage_attempts",
            "ALTER TABLE memory_stage_attempts ADD COLUMN legacy_prompt TEXT",
        ),
        (
            "memory_check_attempts",
            "ALTER TABLE memory_check_attempts ADD COLUMN legacy_prompt TEXT",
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

/// A table whose rows of other chats the scrub edits is never declared as
/// one whose rows all go with a chat: the scrub cannot clear a copy in a
/// column it does not know, in a row that stays. The scrub's list is held
/// to the statements in its source, so a table it starts writing later has
/// to be added there, and then fails here while declared every row going.
#[test]
fn a_table_the_scrub_edits_is_never_declared_every_row_goes() {
    use crate::retire::scrub::EDITED;
    // With LF line ends whatever the checkout wrote.
    let source = concat!(
        include_str!("scrub.rs"),
        include_str!("../../../mc-summary/src/summary/two_pass/closed_material.rs"),
    )
    .replace("\r\n", "\n");
    // The scrub's record of the chat's saved fact ids, keyed by the chat
    // itself: not another chat's row.
    const OWN_RECORD: &str = "schema_migrations_meta";
    // The scrub's SQL is written in capitals, so prose in comments does not
    // match.
    let statement = regex::Regex::new(
        r"\b(?:UPDATE|DELETE\s+FROM|INSERT(?:\s+OR\s+[A-Z]+)?\s+INTO|REPLACE\s+INTO)\s+([A-Za-z_][A-Za-z0-9_]*)",
    )
    .unwrap();
    let written: std::collections::BTreeSet<String> = statement
        .captures_iter(&source)
        .map(|found| found[1].to_owned())
        .filter(|table| table != "SET")
        .collect();
    let listed: std::collections::BTreeSet<String> =
        EDITED.iter().map(|table| (*table).to_owned()).collect();
    let unlisted: Vec<&String> = written
        .iter()
        .filter(|table| !listed.contains(*table) && *table != OWN_RECORD)
        .collect();
    assert!(
        unlisted.is_empty(),
        "the scrub writes {unlisted:?}, which its list does not name"
    );
    let stale: Vec<&String> = listed
        .iter()
        .filter(|table| !written.contains(*table))
        .collect();
    assert!(
        stale.is_empty(),
        "the scrub's list names {stale:?}, which it never writes"
    );
    for table in EDITED {
        assert!(
            !all_rows_go("context", table),
            "{table} is declared every row going"
        );
        if let Some(one) = DELETED.iter().find(|one| one.name == *table) {
            assert_eq!(one.rows, ChatRows::SomeStay, "{table}");
        }
    }
}

/// Rebuild `table` with one more column, `extra` (a column definition) put
/// first and filled with `fill`, keeping its rows, indexes and every trigger
/// whose SQL names the table: a table of the same name as an older build
/// could have created it (SQLite refuses to add such a column later).
fn recreate_with_extra(conn: &Connection, table: &str, extra: &str, fill: &str) {
    let create: String = conn
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = ?1",
            [table],
            |row| row.get(0),
        )
        .unwrap();
    let triggers: Vec<(String, String)> = conn
        .prepare("SELECT name, sql FROM sqlite_schema WHERE type = 'trigger' AND sql LIKE '%' || ?1 || '%'")
        .unwrap()
        .query_map([table], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let indexes: Vec<String> = conn
        .prepare("SELECT sql FROM sqlite_schema WHERE type = 'index' AND tbl_name = ?1 AND sql IS NOT NULL")
        .unwrap()
        .query_map([table], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let columns: Vec<String> = conn
        .prepare("SELECT '\"' || name || '\"' FROM pragma_table_info(?1)")
        .unwrap()
        .query_map([table], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let columns = columns.join(", ");
    let open = create.find('(').unwrap() + 1;
    let created = format!("{}{extra}, {}", &create[..open], &create[open..]);
    let extra_name = extra.split_whitespace().next().unwrap();
    conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
    for (name, _) in &triggers {
        conn.execute_batch(&format!("DROP TRIGGER \"{name}\";"))
            .unwrap();
    }
    conn.execute_batch(&format!(
        "CREATE TEMP TABLE extra_copy AS SELECT * FROM \"{table}\";
         DROP TABLE \"{table}\";
         {created};
         INSERT INTO \"{table}\" ({columns}, {extra_name}) SELECT {columns}, {fill} FROM temp.extra_copy;
         DROP TABLE temp.extra_copy;"
    ))
    .unwrap();
    for sql in indexes {
        conn.execute_batch(&sql).unwrap();
    }
    for (_, sql) in triggers {
        conn.execute_batch(&sql).unwrap();
    }
    conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
}

/// An extra column named like SQLite's row id (`rowid`, `oid`, `_rowid_`,
/// in any case) hides the row id from the delete's statements, which then
/// find other rows than the chat's: on a table with an index on the chat
/// id the delete would stop half way, on one without it would end with the
/// chat's rows left. Such a column is never accepted, even where every row
/// goes: the chat is left stored, with nothing removed.
#[tokio::test(start_paused = true)]
async fn an_extra_column_named_like_the_row_id_leaves_the_chat_stored() {
    let unindexed: String = {
        let dir = tempfile::tempdir().unwrap();
        let conn = store(dir.path());
        assert!(seed_session(&conn, GONE, HARNESS, 2).is_empty());
        DELETED
            .iter()
            .filter(|one| matches!(one.scope, Scope::Harness("") | Scope::Session))
            .map(|one| one.name)
            .filter(|table| all_rows_go("context", table))
            .find(|table| {
                let indexed: bool = conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM pragma_index_list(?1) l
                            JOIN pragma_index_info(l.name) i WHERE i.seqno = 0 AND i.name = 'session_id' AND l.partial = 0)",
                        [table],
                        |row| row.get(0),
                    )
                    .unwrap();
                let without_rowid: Option<bool> = conn
                    .query_row(
                        "SELECT wr FROM pragma_table_list(?1) WHERE schema = 'main' AND type = 'table'",
                        [table],
                        |row| row.get(0),
                    )
                    .ok();
                let rows: i64 = conn
                    .query_row(
                        &format!("SELECT count(*) FROM \"{table}\" WHERE session_id = ?1"),
                        [GONE],
                        |row| row.get(0),
                    )
                    .unwrap_or(0);
                !indexed && without_rowid == Some(false) && rows > 0
            })
            .expect("a removed-whole table without an index on the chat id")
            .to_owned()
    };
    for (table, column) in [("tags", "rowid"), (unindexed.as_str(), "_ROWID_")] {
        let dir = tempfile::tempdir().unwrap();
        let (retire, host) = fixture(dir.path(), "");
        recreate_with_extra(
            &host.conn.lock().unwrap(),
            table,
            &format!("{column} INTEGER"),
            "NULL",
        );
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
    // The third spelling, on its own.
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    recreate_with_extra(&conn, "tags", "OiD INTEGER", "NULL");
    assert_eq!(unknown_tables(&conn).unwrap(), ["tags"]);
}
