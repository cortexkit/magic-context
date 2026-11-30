//! What the undo history records of a memory row's tag.

use rusqlite::params;

use super::*;

fn insert(conn: &Connection, id: i64, tag: &str) {
    conn.execute(
        "INSERT INTO memories (id, level, owner_id, category, origin_category, content,
                               normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
         VALUES (?1, 'project', 'p', 'test:category', ?2, 'text', ?3, 1, 1, 1, 1)",
        params![id, tag, format!("hash-{id}")],
    )
    .unwrap();
}

/// A row may be filed under any profile's tag or a name an older profile
/// used, so history records any tag of the form a profile's categories
/// take, and only a malformed one makes the row unrecordable.
#[test]
fn history_records_a_row_under_any_well_formed_tag() {
    let conn = crate::context_db::ContextDb::fresh_in_memory();
    let recorded = [
        // The coding profile's, another profile's, an older name, and the
        // tag the store upgrade gave user memories.
        "CONSTRAINTS",
        "PEOPLE",
        "KNOWN_ISSUES",
        crate::context_migrations::USER_MEMORY_TAG,
    ];
    for (id, tag) in (1..).zip(recorded) {
        insert(&conn, id, tag);
        let snapshot = history_snapshot(&conn, id).unwrap();
        assert_eq!(
            snapshot.as_ref().map(|snapshot| &snapshot["category"]),
            Some(&Value::from(tag)),
            "{tag}"
        );
    }
    let malformed = [
        "people",
        "P",
        "",
        "NOT A TAG",
        "1PEOPLE",
        "PEOPLE-AND-PLACES",
    ];
    for (id, tag) in (100..).zip(malformed) {
        insert(&conn, id, tag);
        assert_eq!(history_snapshot(&conn, id).unwrap(), None, "{tag:?}");
    }
}
