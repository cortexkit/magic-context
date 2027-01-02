//! What of a deleted chat's state is left in `sessions.db`'s file. The
//! retire clears the chat's state with SQLite's `secure_delete` on, so the
//! rows' bytes and the pages the clear frees are overwritten with zeros
//! rather than left behind (`Store::clear_session_overwriting`).

use std::time::Duration;

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::{params, Connection};

use super::fixture_tests::{GONE, HARNESS, OTHER};
use crate::store::Store;

const RUNNER: &str = "thalamus";
const MARK: &str = "zqsessionsdbchattextzq";
/// The most occurrences allowed to stay: rows SQLite moved while
/// rebalancing a page keep a copy where they moved from (3 of 128 on this
/// fixture); without the secure delete all 128 stay.
const MOST_LEFT: usize = 10;

fn occurrences(bytes: &[u8], needle: &[u8]) -> usize {
    bytes
        .windows(needle.len())
        .filter(|window| *window == needle)
        .count()
}

/// A session store with 60 state texts and 60 app transcript rows of the
/// chat, each carrying [`MARK`], and as many of another chat; checkpointed.
fn seeded(path: &std::path::Path) -> (Store, Connection) {
    let store = Store::open(path).unwrap();
    let raw = Connection::open(path).unwrap();
    raw.busy_timeout(Duration::from_secs(120)).unwrap();
    for i in 0..60 {
        raw.execute(
            "INSERT INTO state_texts (id, text) VALUES (?1, ?2)",
            params![
                format!("gone-{i}"),
                format!("{MARK} state {i} {}", "w ".repeat(400))
            ],
        )
        .unwrap();
        raw.execute(
            "INSERT INTO state_text_refs (runner, harness, session, id) VALUES (?1, ?2, ?3, ?4)",
            params![RUNNER, HARNESS, GONE, format!("gone-{i}")],
        )
        .unwrap();
        raw.execute(
            "INSERT INTO app_read_messages (runner, harness, session, message_id, ordinal, at_ms, row)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                RUNNER,
                HARNESS,
                GONE,
                format!("m{i}"),
                i,
                i,
                format!("{MARK} app {i} {}", "v ".repeat(300))
            ],
        )
        .unwrap();
        raw.execute(
            "INSERT INTO state_texts (id, text) VALUES (?1, ?2)",
            params![
                format!("other-{i}"),
                format!("kept text {i} {}", "k ".repeat(400))
            ],
        )
        .unwrap();
        raw.execute(
            "INSERT INTO state_text_refs (runner, harness, session, id) VALUES (?1, ?2, ?3, ?4)",
            params![RUNNER, HARNESS, OTHER, format!("other-{i}")],
        )
        .unwrap();
    }
    raw.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    (store, raw)
}

/// The chat's state texts and app transcripts are gone from the file after
/// the clear and a checkpoint, apart from at most [`MOST_LEFT`] moved-from
/// copies; another chat's texts stay; the store's `secure_delete` setting
/// is back as it was.
#[test]
fn the_cleared_chats_state_is_not_left_in_the_session_store_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let (store, raw) = seeded(&path);
    let before = occurrences(&std::fs::read(&path).unwrap(), MARK.as_bytes());
    assert!(before >= 120, "{before}");
    let removed = store
        .clear_session_overwriting(&SessionRef::new(RUNNER, HARNESS, GONE))
        .unwrap();
    assert!(removed >= 120, "{removed}");
    assert_eq!(store.secure_delete_setting(), 0);
    raw.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    let live: i64 = raw
        .query_row(
            "SELECT (SELECT count(*) FROM state_texts WHERE instr(text, ?1) > 0)
                  + (SELECT count(*) FROM app_read_messages WHERE instr(row, ?1) > 0)",
            [MARK],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(live, 0);
    let bytes = std::fs::read(&path).unwrap();
    let after = occurrences(&bytes, MARK.as_bytes());
    assert!(after <= MOST_LEFT, "{after} of {before} left");
    assert!(occurrences(&bytes, b"kept text 59") > 0);
}

/// A clear that fails leaves the store connection's `secure_delete` as it
/// was, and removes nothing.
#[test]
fn a_failed_clear_restores_the_secure_delete_setting() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let (store, raw) = seeded(&path);
    raw.execute_batch(
        "CREATE TRIGGER refuse_text_delete BEFORE DELETE ON state_texts
         BEGIN SELECT RAISE(ABORT, 'disk says no'); END;",
    )
    .unwrap();
    let failed = store.clear_session_overwriting(&SessionRef::new(RUNNER, HARNESS, GONE));
    assert!(
        failed.as_ref().is_err_and(|e| e.contains("disk says no")),
        "{failed:?}"
    );
    assert_eq!(store.secure_delete_setting(), 0);
    let refs: i64 = raw
        .query_row(
            "SELECT count(*) FROM state_text_refs WHERE session = ?1",
            [GONE],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(refs, 60);
}
