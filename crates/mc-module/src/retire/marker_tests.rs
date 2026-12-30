//! The guard that proves the delete: every text column of the chat's rows
//! in the `context.db` tables the delete removes rows from (and the excerpt
//! of its kept classification items) carries a marker of one chat, the real
//! retire runs, and then no table or column of either store, the full-text
//! index's segment data included, holds the marker. BLOB columns and the
//! chat's `sessions.db` state are not marked.

use std::sync::Arc;

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::{params, Connection};

use super::fixture_tests::{seed_session, store, AGENT, GONE, HARNESS, OTHER};
use super::support_tests::{keep_state, TestHost};
use crate::retire::rows::{self, Role, Row};
use crate::retire::tables::{Scope, DELETED};
use crate::retire::Retire;

/// A word no seeded row holds by chance.
const MARKER: &str = "zqretiredmarkerzq";

#[tokio::test(start_paused = true)]
async fn a_round_leaves_non_text_search_owners_and_counts_them_once() {
    use super::support_tests::{complete, opened, Listed};
    use crate::retire::REPEAT_AFTER;

    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    conn.execute_batch(
        "DELETE FROM message_fts_rowid_map_backfill_state;
         INSERT INTO message_history_fts(session_id,message_id,message_ordinal,role,content) VALUES
             (17, 'integer-owner', 1, 'user', 'not attributed'),
             (x'2f', 'blob-owner', 1, 'user', 'not attributed'),
             (NULL, 'missing-owner', 1, 'user', 'not attributed'),
             ('first', 42, 1, 'user', 'owned by first'),
             ('second', 'second-message', 1, 'user', 'owned by second');",
    )
    .unwrap();
    let listing = complete(
        vec![
            opened(AGENT, AGENT, HARNESS, "first"),
            opened(AGENT, AGENT, HARNESS, "second"),
        ],
        true,
    );
    let host = Arc::new(TestHost::new(conn, dir.path()));
    let retire = Retire::new(Listed::with([listing]), Arc::clone(&host));
    retire.check().await;
    tokio::time::advance(REPEAT_AFTER).await;
    let (_, logs) = crate::test_log::logged_async(retire.check()).await;
    let conn = host.conn.lock().unwrap();
    for chat in ["first", "second"] {
        assert_eq!(rows::decided(&conn, chat).unwrap().unwrap().0, "deleted");
    }
    let owners: Vec<String> = conn
        .prepare("SELECT typeof(session_id) FROM message_history_fts ORDER BY rowid")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(owners, ["integer", "blob", "null"]);
    let reported: Vec<_> = logs
        .lines()
        .filter(|line| line.contains("left search rows whose chat owner is not text"))
        .collect();
    assert_eq!(reported.len(), 1, "{logs}");
    assert!(reported[0].contains("rows=2"), "{logs}");
}

/// Columns that name the chat, its agent or link rows, which a marker
/// would break.
fn key_column(column: &str) -> bool {
    matches!(
        column,
        "session_id"
            | "source_session_id"
            | "harness"
            | "publication_id"
            | "runner"
            | "session"
            | "agent_id"
    )
}

/// Every table and column, with how the chat's rows of it are selected.
fn text_columns(conn: &Connection, table: &str) -> Vec<String> {
    conn.prepare("SELECT name, upper(type) FROM pragma_table_xinfo(?1) WHERE hidden = 0")
        .unwrap()
        .query_map([table], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
        .into_iter()
        .filter(|(name, kind)| !key_column(name) && (kind.contains("TEXT") || kind.is_empty()))
        .map(|(name, _)| name)
        .collect()
}

fn rows_of(scope: Scope) -> Option<&'static str> {
    Some(match scope {
        Scope::Harness(_) | Scope::Session | Scope::MessageText => "session_id = ?1",
        Scope::Publication | Scope::SourceSession => "source_session_id = ?1",
        Scope::OfPublication => "publication_id = 'pub-' || ?1",
        Scope::FactLink => return None,
    })
}

/// Put the marker into every text column of the chat's rows of every
/// table the delete covers, where the column takes it (a column with a
/// CHECK or a JSON shape refuses it and keeps its value). Returns how many
/// columns took it.
fn mark(conn: &Connection) -> usize {
    // Marking updates full-text rows, and an update of one deletes its old
    // version: with secure-delete on, that leaves no earlier copy of the
    // marker in the index's segments for the retire to be blamed for.
    let secure = |on: i64| {
        conn.execute(
            "INSERT INTO message_history_fts(message_history_fts, rank) VALUES ('secure-delete', ?1)",
            [on],
        )
        .unwrap()
    };
    secure(1);
    let mut marked = 0;
    for table in DELETED {
        let Some(filter) = rows_of(table.scope) else {
            continue;
        };
        for column in text_columns(conn, table.name) {
            // A column the delete selects rows by keeps its value.
            if let Scope::Harness(filter) = table.scope {
                if filter.contains(column.as_str()) {
                    continue;
                }
            }
            // Deleting the chat records that its project lost one, under the
            // project's name, so that name isn't the chat's own text.
            if (table.name, column.as_str()) == ("session_projects", "project_path") {
                continue;
            }
            // Smart notes stay as project property; only the chat's own
            // session notes are marked.
            let extra = if table.name == "notes" {
                " AND type = 'session'"
            } else {
                ""
            };
            let sql = format!(
                "UPDATE \"{}\" SET \"{column}\" = COALESCE(\"{column}\", '') || ' {MARKER}'
                  WHERE {filter}{extra}",
                table.name
            );
            if conn.execute(&sql, [GONE]).map(|n| n > 0).unwrap_or(false) {
                marked += 1;
            }
        }
    }
    secure(0);
    // The excerpt a kept classification item keeps until the delete clears it.
    conn.execute(
        "UPDATE memory_classification_items SET excerpt = excerpt || ?2 WHERE source_session_id = ?1",
        params![GONE, format!(" {MARKER}")],
    )
    .unwrap();
    marked
}

/// Every table and column of a store holding the marker. A full-text
/// index's segment data is binary and is searched apart.
fn holding(conn: &Connection) -> Vec<String> {
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let mut found = Vec::new();
    for table in tables {
        if table.ends_with("_data") || table.ends_with("_idx") {
            continue;
        }
        let columns: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_xinfo(?1)")
            .unwrap()
            .query_map([&table], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for column in columns {
            let sql = format!(
                "SELECT count(*) FROM \"{table}\" WHERE instr(CAST(\"{column}\" AS TEXT), ?1) > 0"
            );
            let Ok(count) = conn.query_row(&sql, [MARKER], |row| row.get::<_, i64>(0)) else {
                continue;
            };
            if count > 0 {
                found.push(format!("{table}.{column} ({count})"));
            }
        }
    }
    found
}

#[tokio::test]
async fn no_marker_in_the_text_columns_of_the_chats_context_rows_is_left_in_either_store() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    // A store that lived through the first plugin versions: their leftover
    // tables with chat text are marked and must be cleared too.
    super::fixture_tests::add_legacy_tables(&conn);
    for session in [GONE, OTHER] {
        assert!(seed_session(&conn, session, HARNESS, 3).is_empty());
    }
    let marked = mark(&conn);
    assert!(marked > 60, "only {marked} columns took the marker");
    let legacy_marked = holding(&conn);
    for column in ["recalls.original_content", "session_notes.content"] {
        assert!(
            legacy_marked
                .iter()
                .any(|held| held.starts_with(&format!("{column} ("))),
            "{column} did not take the marker: {legacy_marked:?}"
        );
    }
    rows::insert(
        &conn,
        &Row {
            session: SessionRef::new("thalamus-harness", HARNESS, GONE),
            agent_id: AGENT.into(),
            role: Role::Head,
        },
        1,
    )
    .unwrap();
    let host = Arc::new(TestHost::new(conn, dir.path()));
    keep_state(
        &host.store,
        &SessionRef::new("thalamus-harness", HARNESS, GONE),
    );
    let sessions = Connection::open(dir.path().join("sessions.db")).unwrap();
    for table in ["memory_contexts", "session_states"] {
        let _ = sessions.execute(
            &format!("UPDATE {table} SET context = context WHERE session = ?1"),
            [GONE],
        );
    }
    sessions
        .execute(
            "UPDATE memory_contexts SET context = json_set(context, '$.note', ?2) WHERE session = ?1",
            params![GONE, MARKER],
        )
        .unwrap();
    assert!(!holding(&sessions).is_empty());
    assert!(holding(&host.conn.lock().unwrap()).len() > 30);

    let retire = Retire::new(super::support_tests::nothing_listed(), Arc::clone(&host));
    super::support_tests::delete_recorded(&retire, AGENT).await;
    assert_eq!(
        rows::decided(&host.conn.lock().unwrap(), GONE)
            .unwrap()
            .map(|(state, _)| state)
            .as_deref(),
        Some("deleted")
    );
    assert_eq!(holding(&host.conn.lock().unwrap()), Vec::<String>::new());
    assert_eq!(holding(&sessions), Vec::<String>::new());
    // Nor does the search index's own segment data: the delete removes the
    // words with FTS5's secure-delete on.
    let segments: i64 = host
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT count(*) FROM message_history_fts_data WHERE instr(CAST(block AS TEXT), ?1) > 0",
            [MARKER],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(segments, 0);
}

/// After a retire the message search index is FTS5 format 5 (secure-delete
/// was used, then turned off). The module's own SQLite still searches it,
/// indexes into it and deletes from it.
#[tokio::test]
async fn the_index_after_a_retire_is_format_five_and_still_works() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    assert!(seed_session(&conn, GONE, HARNESS, 3).is_empty());
    crate::retire::delete::delete_session(
        &mut conn,
        super::fixture_tests::everything(HARNESS, GONE),
    )
    .unwrap();
    let config: Vec<(String, i64)> = conn
        .prepare("SELECT k, v FROM message_history_fts_config ORDER BY k")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        config,
        [("secure-delete".to_owned(), 0), ("version".to_owned(), 5)]
    );
    use cortexkit_role_compaction::part::{Part, PartBody};
    use cortexkit_role_compaction::read::{Entry, Role as Speaker};
    let entries: Vec<Entry> = (1..=3)
        .map(|n| {
            Entry::new(
                n,
                format!("m-{n}"),
                Speaker::User,
                n,
                vec![Part::new(
                    format!("p{n}"),
                    PartBody::Text {
                        text: format!("a later line about turbines {n}").into(),
                    },
                )],
            )
        })
        .collect();
    crate::search::messages::index(&mut conn, HARNESS, "ses_later", &entries).unwrap();
    let found: i64 = conn
        .query_row(
            "SELECT count(*) FROM message_history_fts WHERE message_history_fts MATCH 'turbines'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(found, 3);
    crate::search::messages::forget_from(&mut conn, HARNESS, "ses_later", 2).unwrap();
    let found: i64 = conn
        .query_row(
            "SELECT count(*) FROM message_history_fts WHERE message_history_fts MATCH 'turbines'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(found, 1);
}
