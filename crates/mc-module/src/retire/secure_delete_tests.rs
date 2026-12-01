//! FTS5's `secure-delete` option for the message search index, measured
//! three ways: never on, always on, and on only around a retire's removal
//! of a chat's full-text rows, which is what the delete does
//! ([`crate::retire::delete`]). It records whether the deleted words stay in
//! the index's segment data, what each costs the 300,000-row delete and
//! ordinary indexing, and what it does to the index's stored format. Run in
//! release with `--ignored --nocapture`.

use std::time::{Duration, Instant};

use cortexkit_role_compaction::part::{Part, PartBody};
use cortexkit_role_compaction::read::{Entry, Role};
use rusqlite::{params, Connection};

use super::fixture_tests::{everything, seed_messages, store, GONE, HARNESS};
use crate::retire::delete::delete_session;

const MARKER: &str = "zqsecuremarkerzq";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    /// The option is never set.
    Off,
    /// Set on the table before anything is written, and left on.
    On,
    /// Set just before the delete and cleared right after it.
    AroundTheDelete,
}

fn secure(conn: &Connection, on: bool) {
    conn.execute(
        "INSERT INTO message_history_fts(message_history_fts, rank) VALUES ('secure-delete', ?1)",
        [i64::from(on)],
    )
    .unwrap();
}

fn delete(conn: &mut Connection, mode: Mode) -> Duration {
    if mode == Mode::AroundTheDelete {
        secure(conn, true);
    }
    let started = Instant::now();
    delete_session(conn, everything(HARNESS, GONE)).unwrap();
    let took = started.elapsed();
    if mode == Mode::AroundTheDelete {
        secure(conn, false);
    }
    took
}

fn marked_blocks(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT count(*) FROM message_history_fts_data WHERE instr(CAST(block AS TEXT), ?1) > 0",
        [MARKER],
        |row| row.get(0),
    )
    .unwrap()
}

fn config(conn: &Connection) -> String {
    conn.prepare("SELECT k || '=' || v FROM message_history_fts_config ORDER BY k")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
        .join(",")
}

#[test]
#[ignore = "a measurement; run in release with --ignored --nocapture"]
fn secure_delete_leaves_no_deleted_word_in_the_index_and_what_it_costs() {
    for mode in [Mode::Off, Mode::On, Mode::AroundTheDelete] {
        // 1. The retired chat's words in the segment data after the delete.
        let dir = tempfile::tempdir().unwrap();
        let mut conn = store(dir.path());
        if mode == Mode::On {
            secure(&conn, true);
        }
        for (session, n) in [(GONE, 0), ("ses_live", 1)] {
            for ordinal in 0..200 {
                conn.execute(
                    "INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content)
                     VALUES (?1, ?2, ?3, 'user', ?4)",
                    params![
                        session,
                        ordinal,
                        format!("m{ordinal}"),
                        if n == 0 { format!("{MARKER} line {ordinal}") } else { format!("live line {ordinal}") }
                    ],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO message_fts_rowid_map (session_id, message_ordinal, fts_rowid)
                     VALUES (?1, ?2, last_insert_rowid())",
                    params![session, ordinal],
                )
                .unwrap();
            }
        }
        let before = marked_blocks(&conn);
        delete(&mut conn, mode);
        let after = marked_blocks(&conn);
        let found: i64 = conn
            .query_row(
                "SELECT count(*) FROM message_history_fts WHERE message_history_fts MATCH ?1",
                [MARKER],
                |row| row.get(0),
            )
            .unwrap();
        eprintln!(
            "SECURE {mode:?}: blocks holding the word before {before}, after {after}; MATCH finds {found}; config {}",
            config(&conn)
        );

        // 2. The 300,000-row delete.
        let dir = tempfile::tempdir().unwrap();
        let mut conn = store(dir.path());
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        if mode == Mode::On {
            secure(&conn, true);
        }
        conn.execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200000)
             INSERT INTO tags (session_id, harness, message_id, type, tag_number, byte_size)
             SELECT ?1, ?2, 'msg-' || i, 'message', i, 100 FROM n",
            params![GONE, HARNESS],
        )
        .unwrap();
        seed_messages(&conn, GONE, HARNESS, 50_000);
        seed_messages(&conn, "ses_live", HARNESS, 50_000);
        conn.execute(
            "INSERT OR REPLACE INTO message_fts_rowid_map_backfill_state (id, watermark_rowid, completed, updated_at) VALUES (1, 0, 1, 0)",
            [],
        )
        .unwrap();
        let took = delete(&mut conn, mode);
        eprintln!("SECURE {mode:?}: 300,000-row delete (50,000 full-text rows) in {took:?}");

        // 3. Ordinary indexing: 100,000 messages in pages of 1,000, then the
        // newest message edited 1,000 times (each edit deletes its row).
        if mode == Mode::AroundTheDelete {
            continue;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut conn = store(dir.path());
        if mode == Mode::On {
            secure(&conn, true);
        }
        let entry = |n: u64, text: String| {
            Entry::new(
                n,
                format!("m-{n}"),
                Role::User,
                n,
                vec![Part::new(
                    format!("p{n}"),
                    PartBody::Text { text: text.into() },
                )],
            )
        };
        let mut all: Vec<Entry> = Vec::new();
        let started = Instant::now();
        for page in 0..100u64 {
            all.extend(
                (page * 1000 + 1..=page * 1000 + 1000)
                    .map(|n| entry(n, format!("a searchable line number {n}"))),
            );
            crate::search::messages::index(&mut conn, HARNESS, "ses_live", &all).unwrap();
        }
        let indexed = started.elapsed();
        let started = Instant::now();
        for edit in 0..1000u64 {
            let last = all.len() - 1;
            all[last] = entry(100_000, format!("the newest line, edit {edit}"));
            crate::search::messages::index(&mut conn, HARNESS, "ses_live", &all).unwrap();
        }
        eprintln!(
            "SECURE {mode:?}: indexing 100,000 messages in {indexed:?}; 1,000 edits of the newest in {:?}",
            started.elapsed()
        );
    }
}
