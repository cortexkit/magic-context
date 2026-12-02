//! The historic leftover tables real stores carry from earlier plugin
//! versions: a retire knows them by name, deletes the chat's rows of the two
//! that hold chat text, keeps the others, and works the same on a store
//! that has none of them.

use std::sync::Arc;

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::Connection;

use super::fixture_tests::{add_legacy_tables, seed_session, store, AGENT, GONE, HARNESS, OTHER};
use super::support_tests::{keep_state, TestHost};
use crate::retire::rows::{self, Role, Row};
use crate::retire::Retire;

const RUNNER: &str = "thalamus-harness";

fn stamp(conn: &Connection, session: &str) {
    rows::insert(
        conn,
        &Row {
            session: SessionRef::new(RUNNER, HARNESS, session),
            agent_id: AGENT.into(),
            role: Role::Head,
        },
        1,
    )
    .unwrap();
}

/// Rows of the leftover tables for the retired chat and another chat.
fn fill_legacy(conn: &Connection) {
    for session in [GONE, OTHER] {
        conn.execute(
            "INSERT INTO recalls VALUES (1, ?1, 'recalled text of ' || ?1, 1), (2, ?1, 'more of ' || ?1, 2)",
            [session],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_notes (session_id, content, created_at) VALUES (?1, 'a note of ' || ?1, 1)",
            [session],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO smart_notes (project_path, content, surface_condition, created_session_id, created_at, updated_at)
             VALUES ('proj-1', 'a smart note made in ' || ?1, 'always', ?1, 1, 1)",
            [session],
        )
        .unwrap();
    }
    conn.execute_batch(
        "INSERT INTO session_project_backfill_state (harness, status) VALUES ('opencode', 'completed');
         INSERT INTO mirror_memory_repair_state (id, dirty, updated_at) VALUES (1, 0, 0);",
    )
    .unwrap();
}

fn rows_of(conn: &Connection, sql: &str, session: &str) -> i64 {
    conn.query_row(sql, [session], |row| row.get(0)).unwrap()
}

/// On a store with every leftover table, a retire deletes the chat (not
/// `store_not_known`): its recalls and old notes go, another chat's stay, and
/// the kept tables are untouched. On a fresh store without them the same
/// retire deletes the chat too.
#[tokio::test]
async fn a_retire_deletes_on_a_store_with_the_historic_tables_and_on_one_without() {
    for legacy in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let conn = store(dir.path());
        if legacy {
            add_legacy_tables(&conn);
            fill_legacy(&conn);
        }
        assert!(seed_session(&conn, GONE, HARNESS, 2).is_empty());
        stamp(&conn, GONE);
        let kept_before = legacy.then(|| {
            super::fixture_tests::dump(&conn)
                .into_iter()
                .filter(|(table, _)| {
                    [
                        "smart_notes",
                        "session_project_backfill_state",
                        "mirror_memory_repair_state",
                    ]
                    .contains(&table.as_str())
                })
                .collect::<Vec<_>>()
        });
        let host = Arc::new(TestHost::new(conn, dir.path()));
        keep_state(&host.store, &SessionRef::new(RUNNER, HARNESS, GONE));
        let retire = Retire::new(super::support_tests::nothing_listed(), Arc::clone(&host));
        super::support_tests::delete_recorded(&retire, AGENT).await;
        let conn = host.conn.lock().unwrap();
        assert_eq!(
            rows::decided(&conn, GONE)
                .unwrap()
                .map(|(state, _)| state)
                .as_deref(),
            Some("deleted"),
            "legacy tables: {legacy}"
        );
        if let Some(kept_before) = kept_before {
            for table in ["recalls", "session_notes"] {
                let sql = format!("SELECT count(*) FROM {table} WHERE session_id = ?1");
                assert_eq!(rows_of(&conn, &sql, GONE), 0, "{table}");
                assert!(rows_of(&conn, &sql, OTHER) > 0, "{table}");
            }
            let kept_after: Vec<_> = super::fixture_tests::dump(&conn)
                .into_iter()
                .filter(|(table, _)| {
                    [
                        "smart_notes",
                        "session_project_backfill_state",
                        "mirror_memory_repair_state",
                    ]
                    .contains(&table.as_str())
                })
                .collect();
            assert_eq!(kept_after, kept_before);
        }
    }
}

/// Nothing on this line writes the two leftover tables that hold chat
/// text, so a chat being deleted can't get rows there again and the
/// store's fence needs no trigger on them. A writer added later fails this
/// test until the fence covers its table.
#[test]
fn no_rust_code_writes_the_historic_tables_that_hold_chat_text() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut writers = Vec::new();
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if !name.ends_with(".rs") || name.ends_with("_tests.rs") || name == "tests.rs" {
                continue;
            }
            let text = crate::embedded_text_tests::source_text(&path)
                .to_ascii_uppercase()
                .replace(['\n', ' ', '"', '`'], "");
            for table in ["RECALLS", "SESSION_NOTES"] {
                for verb in [
                    "INSERTINTO",
                    "INSERTORREPLACEINTO",
                    "INSERTORIGNOREINTO",
                    "REPLACEINTO",
                    "UPDATE",
                ] {
                    if text.contains(&format!("{verb}{table}("))
                        || text.contains(&format!("{verb}{table}SET"))
                        || text.contains(&format!("{verb}{table}VALUES"))
                        || text.contains(&format!("{verb}{table}SELECT"))
                    {
                        writers.push(format!(
                            "{}: {verb} {table}",
                            crate::embedded_text_tests::relative_name(&root, &path)
                        ));
                    }
                }
            }
        }
    }
    assert!(writers.is_empty(), "{writers:#?}");
}

/// The chat's text in a leftover table is overwritten when its rows go
/// (SQLite's `secure_delete`, on for the whole delete), not left in freed pages of
/// the store's file; another chat's text in the same table stays.
#[test]
fn the_chats_recalled_text_is_not_left_in_the_store_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let mut conn = store(dir.path());
    add_legacy_tables(&conn);
    const SECRET: &str = "zqrecalledsecretzq";
    // Seeding moves cells between pages as they fill; with secure_delete on
    // here the moved-from copies are zeroed, so only the delete's own
    // handling decides what is left after it.
    conn.pragma_update(None, "secure_delete", 1).unwrap();
    for n in 0..50 {
        conn.execute(
            "INSERT INTO recalls VALUES (?1, ?2, ?3, 1)",
            rusqlite::params![n, GONE, format!("{SECRET} {n} {}", "x".repeat(200))],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_notes (session_id, content, created_at) VALUES (?1, ?2, 1)",
            rusqlite::params![GONE, format!("{SECRET} note {n}")],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO recalls VALUES (1, ?1, 'kept text of another chat', 1)",
        [OTHER],
    )
    .unwrap();
    conn.pragma_update(None, "secure_delete", 0).unwrap();
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    let contains = |bytes: &[u8], needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
    assert!(contains(&std::fs::read(&path).unwrap(), SECRET.as_bytes()));
    crate::retire::delete::delete_session(
        &mut conn,
        super::fixture_tests::everything(HARNESS, GONE),
    )
    .unwrap();
    let secure: i64 = conn
        .pragma_query_value(None, "secure_delete", |row| row.get(0))
        .unwrap();
    assert_eq!(secure, 0, "the setting is back as it was");
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    drop(conn);
    let after = std::fs::read(&path).unwrap();
    assert!(!contains(&after, SECRET.as_bytes()));
    assert!(contains(&after, b"kept text of another chat"));
}
