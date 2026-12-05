//! What of the deleted chat's text is left in the store's file. SQLite
//! leaves a deleted row's bytes in the page it was on, and a freed page's
//! bytes as they were, until something overwrites them; the delete runs
//! with `secure_delete` on, so both are overwritten at once.
//!
//! One kind of copy remains, a stated limit: deleting a row rebalances its
//! page with its neighbours, which moves the chat's rows not yet deleted to
//! other places, and SQLite does not clear the place a row moved from. Those
//! copies sit in unallocated space inside live pages, where no query reads
//! them, and go as those pages are rewritten. On this fixture 1 of 305
//! occurrences stays (257 did before every transaction of the delete had
//! `secure_delete` on).

use std::collections::BTreeMap;
use std::path::Path;

use rusqlite::{params, Connection};

use super::fixture_tests::{everything, store, GONE, HARNESS, OTHER};
use crate::retire::delete::delete_session;

const SECRET: &str = "zqdeletedchattextzq";
const KEPT: &str = "kept words of another chat";
/// The most occurrences allowed to stay: the fixture leaves 1, and 11 when
/// it starts from a compacted store; well under the 257 left without the
/// secure delete.
const MOST_LEFT: usize = 25;

fn occurrences(bytes: &[u8], needle: &[u8]) -> usize {
    bytes
        .windows(needle.len())
        .filter(|window| *window == needle)
        .count()
}

/// Where `needle` is in the store at `path`, after a checkpoint: the live
/// rows that hold it (`table.column`), and for each page of the file that
/// holds it, the table and page type SQLite's `dbstat` gives it, or `free`
/// for a page no table uses.
struct Found {
    rows: Vec<String>,
    pages: Vec<String>,
    occurrences: usize,
}

fn find(path: &Path, needle: &str) -> Found {
    let conn = Connection::open(path).unwrap();
    let tables: Vec<String> = conn
        .prepare(
            "SELECT name FROM pragma_table_list WHERE schema = 'main' AND type IN ('table', 'shadow')",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let mut rows = Vec::new();
    for table in tables {
        let names: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info(?1)")
            .unwrap()
            .query_map([&table], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let mut statement = conn.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
        let mut found = statement.query([]).unwrap();
        while let Some(row) = found.next().unwrap() {
            for (n, name) in names.iter().enumerate() {
                if let rusqlite::types::ValueRef::Text(bytes)
                | rusqlite::types::ValueRef::Blob(bytes) = row.get_ref(n).unwrap()
                {
                    if occurrences(bytes, needle.as_bytes()) > 0 {
                        rows.push(format!("{table}.{name}"));
                    }
                }
            }
        }
    }
    let page_size: i64 = conn
        .pragma_query_value(None, "page_size", |row| row.get(0))
        .unwrap();
    let owners: BTreeMap<i64, String> = conn
        .prepare("SELECT pageno, name || ' ' || pagetype FROM dbstat('main')")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let bytes = std::fs::read(path).unwrap();
    let pages = bytes
        .chunks(page_size as usize)
        .enumerate()
        .filter(|(_, page)| occurrences(page, needle.as_bytes()) > 0)
        .map(|(n, _)| {
            owners
                .get(&(n as i64 + 1))
                .cloned()
                .unwrap_or_else(|| "free".into())
        })
        .collect();
    Found {
        rows,
        pages,
        occurrences: occurrences(&bytes, needle.as_bytes()),
    }
}

fn message(conn: &Connection, session: &str, ordinal: i64, text: &str) {
    conn.execute(
        "INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content)
         VALUES (?1, ?2, ?3, 'user', ?4)",
        params![session, ordinal, format!("m{ordinal}"), text],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message_fts_rowid_map (session_id, message_ordinal, fts_rowid)
         VALUES (?1, ?2, last_insert_rowid())",
        params![session, ordinal],
    )
    .unwrap();
}

/// The chat's messages (short ones, and long ones that spill onto overflow
/// pages) and its summaries hold a word no other chat has. After the delete
/// and a checkpoint no live row and no free page holds it; what is left is
/// only in unallocated space inside live pages of the message index's
/// content table, at most [`MOST_LEFT`] times. Another chat's text in the
/// same tables stays.
#[test]
fn the_deleted_chats_text_is_left_only_where_a_page_was_reorganized() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let mut conn = store(dir.path());
    // Seeding moves rows between pages as they fill; with secure_delete on
    // here the copies seeding leaves behind are fewer, so the delete's own
    // handling decides most of what is left after it.
    conn.pragma_update(None, "secure_delete", 1).unwrap();
    for ordinal in 0..300 {
        let padding = if ordinal % 10 == 0 { 9_000 } else { 200 };
        message(
            &conn,
            GONE,
            ordinal,
            &format!("{SECRET} message {ordinal} {}", "y".repeat(padding)),
        );
        message(&conn, OTHER, ordinal, &format!("{KEPT} {ordinal}"));
    }
    for sequence in 0..40 {
        conn.execute(
            "INSERT INTO compartments (session_id, harness, sequence, start_message, end_message, title, content, created_at)
             VALUES (?1, ?2, ?3, 1, 2, 'title', ?4, 1)",
            params![GONE, HARNESS, sequence, format!("{SECRET} summary {sequence}")],
        )
        .unwrap();
    }
    conn.pragma_update(None, "secure_delete", 0).unwrap();
    // The rowid map is complete, so the delete finds the chat's messages
    // through it, as on a store whose backfill has run.
    conn.execute(
        "INSERT OR REPLACE INTO message_fts_rowid_map_backfill_state (id, watermark_rowid, completed, updated_at) VALUES (1, 0, 1, 0)",
        [],
    )
    .unwrap();
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    let before = find(&path, SECRET);
    assert!(before.occurrences >= 300, "{}", before.occurrences);

    delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
    let secure: i64 = conn
        .pragma_query_value(None, "secure_delete", |row| row.get(0))
        .unwrap();
    assert_eq!(secure, 0, "the setting is back as it was");
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    let after = find(&path, SECRET);
    assert_eq!(after.rows, Vec::<String>::new(), "a live row holds it");
    assert!(
        after
            .pages
            .iter()
            .all(|page| page.starts_with("message_history_fts_content ")),
        "left outside the index's content pages: {:?}",
        after.pages
    );
    assert!(
        after.occurrences <= MOST_LEFT,
        "{} of {} occurrences left, in {:?}",
        after.occurrences,
        before.occurrences,
        after.pages
    );
    let kept = std::fs::read(&path).unwrap();
    assert!(occurrences(&kept, KEPT.as_bytes()) > 0);
}
