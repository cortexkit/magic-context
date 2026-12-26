//! The bulk indexer writes the same rows whether it prepares each insert
//! anew or reuses prepared statements: a fixture chat is indexed, grown,
//! edited at its newest message and reconciled, and every row of the four
//! index tables (times left out) is compared, byte for byte through its
//! SHA-256, with what the per-row `execute` code wrote.

use cortexkit_role_compaction::part::{Part, PartBody};
use cortexkit_role_compaction::read::{Entry, Role};
use rusqlite::Connection;
use sha2::{Digest, Sha256};

/// The digest the indexer's rows had when every insert was prepared anew
/// (`conn.execute` per row), before the statements were reused.
const BEFORE: &str = "c49bea76bccb900d826cbbd9f38d8618a3f7f94dc1a79808d25b5f3ad51811fe";

fn entry(ordinal: u64, text: &str) -> Entry {
    let role = if ordinal.is_multiple_of(3) {
        Role::Assistant
    } else {
        Role::User
    };
    let body = if text.is_empty() {
        Vec::new()
    } else {
        vec![Part::new(
            format!("p{ordinal}"),
            PartBody::Text {
                text: text.to_owned().into(),
            },
        )]
    };
    Entry::new(ordinal, format!("m-{ordinal}"), role, ordinal, body)
}

fn chat(count: u64, newest: &str) -> Vec<Entry> {
    (1..=count)
        .map(|n| {
            if n == count {
                entry(n, newest)
            } else if n % 17 == 0 {
                entry(n, "")
            } else {
                entry(n, &format!("line {n} of the chat, with words {}", n * 7))
            }
        })
        .collect()
}

fn digest(conn: &Connection) -> String {
    let mut all = String::new();
    for sql in [
        "SELECT json_array(rowid, session_id, message_ordinal, message_id, role, content)
           FROM message_history_fts ORDER BY rowid",
        "SELECT json_array(session_id, message_ordinal, fts_rowid, message_time_ms)
           FROM message_fts_rowid_map ORDER BY session_id, message_ordinal",
        "SELECT json_array(session_id, message_id, message_ordinal, source_version,
                           normalized_content_hash, role, harness)
           FROM message_history_source ORDER BY session_id, message_ordinal",
        "SELECT json_array(session_id, last_indexed_ordinal, dirty_floor_ordinal, harness)
           FROM message_history_index ORDER BY session_id",
    ] {
        let rows: Vec<String> = conn
            .prepare(sql)
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        all.push_str(&rows.join("\n"));
        all.push('\n');
    }
    format!("{:x}", Sha256::digest(all.as_bytes()))
}

#[test]
fn reused_statements_write_the_same_index_rows_as_statements_prepared_per_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    drop(crate::context_db::ContextDb::create_for_tests(&path).unwrap());
    let mut conn = Connection::open(&path).unwrap();
    // Indexed in batches, then grown with its newest message edited twice.
    super::index(&mut conn, "pi", "s-1", &chat(1_200, "first")).unwrap();
    super::index(&mut conn, "pi", "s-1", &chat(1_200, "first, grown")).unwrap();
    super::index(&mut conn, "pi", "s-1", &chat(1_450, "second")).unwrap();
    super::index(&mut conn, "opencode", "s-2", &chat(300, "other")).unwrap();
    // Older messages changed after a restart are rebuilt.
    let mut edited = chat(1_450, "second");
    edited[10] = entry(11, "an edited older line");
    super::reconcile(
        &mut conn,
        &super::IndexGeneration::default(),
        "pi",
        "s-1",
        &edited,
    )
    .unwrap();
    let found = digest(&conn);
    eprintln!("index rows digest: {found}");
    assert_eq!(found, BEFORE);
}

/// Two indexes contain `updated_at`, and SQLite rewrites their entries when an
/// update names the column, whatever the value. A trigger on the column fires
/// for just those updates.
#[test]
fn a_new_message_leaves_the_indexes_on_the_time_of_its_progress_row_alone() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    super::index(&mut conn, "pi", "s", &chat(1, "first")).unwrap();
    conn.execute_batch(
        "CREATE TEMP TABLE touched (column_name TEXT);
         CREATE TEMP TRIGGER touched_time AFTER UPDATE OF updated_at ON message_history_index
         BEGIN INSERT INTO touched VALUES ('updated_at'); END;
         CREATE TEMP TRIGGER touched_progress AFTER UPDATE OF last_indexed_ordinal ON message_history_index
         BEGIN INSERT INTO touched VALUES ('last_indexed_ordinal'); END;",
    )
    .unwrap();
    for count in 2..=4 {
        super::index(&mut conn, "pi", "s", &chat(count, "next")).unwrap();
    }
    let touched = |column: &str| -> i64 {
        conn.query_row(
            "SELECT count(*) FROM touched WHERE column_name = ?1",
            [column],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(touched("last_indexed_ordinal"), 3);
    assert_eq!(touched("updated_at"), 0);
    assert_eq!(super::watermark(&conn, "s").unwrap(), 4);
}
