use super::*;
use crate::context_db::ContextDb;
#[cfg(test)]
use serde_json::json;
use serde_json::Value;

pub const HARNESS: &str = "pi";
pub const SESSION: &str = "chat";
pub const PROJECT: &str = "pj-api";

pub struct Chat {
    _dir: tempfile::TempDir,
    pub db: ContextDb,
}

impl Chat {
    #[allow(
        clippy::new_without_default,
        reason = "Creates and opens a temporary store"
    )]
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap();
        db.with_connection(|conn| crate::memory_profile::visibility::install_sql(conn).unwrap());
        Self { _dir: dir, db }
    }

    pub fn execute(&self, sql: &str, params: impl rusqlite::Params) {
        self.db
            .with_connection(|conn| conn.execute(sql, params))
            .unwrap();
    }

    pub fn memory(&self, id: i64, global: Option<&str>, content: &str) {
        self.execute(
            "INSERT INTO memories(id, global_id, level, owner_id, category, origin_category, content,
                 normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
             VALUES (?1, ?2, 'project', ?3, 'swe:architecture', 'ARCHITECTURE', ?4, ?5, 1, 1, 1, 1)",
            params![
                id,
                global,
                PROJECT,
                content,
                crate::memory_writes::normalized_hash(content)
            ],
        );
    }

    pub fn note(&self, id: i64, kind: &str, session: &str, content: &str) {
        self.execute(
            "INSERT INTO notes(id, type, status, content, session_id, harness, project_path,
                 created_at, updated_at) VALUES (?1, ?2, 'active', ?3, ?4, ?5, ?6, 1, 1)",
            params![id, kind, content, session, HARNESS, PROJECT],
        );
    }

    /// The old numbers a move left the chat with.
    pub fn old(&self, memories: Value, notes: Value) {
        self.execute(
            "INSERT OR REPLACE INTO session_moved_numbers VALUES (?1, ?2, ?3, ?4)",
            params![SESSION, HARNESS, memories.to_string(), notes.to_string()],
        );
    }

    pub fn left(&self) -> Option<Numbers> {
        self.db
            .with_connection(|conn| load(conn, HARNESS, SESSION))
            .unwrap()
    }

    /// The numbers that still have an old meaning: memories, then notes.
    pub fn left_numbers(&self) -> (Vec<i64>, Vec<i64>) {
        let old = self.left().unwrap_or_default();
        (
            old.memories.iter().map(|(number, _)| *number).collect(),
            old.notes.iter().map(|(number, _)| *number).collect(),
        )
    }
}

#[cfg(test)]
/// Only what a chat reads with the memory's text settles a number.
#[test]
fn shown_removes_exactly_the_numbers_it_is_given() {
    let chat = Chat::new();
    chat.old(
        json!([[1, "a.m1"], [2, "a.m2"], [2, "b.m2"], [12, null]]),
        json!([[1, 7], [2, null]]),
    );
    let forget = |memories: &[i64], notes: &[i64]| {
        chat.db
            .with_connection(|conn| shown(conn, HARNESS, SESSION, memories, notes))
            .unwrap();
    };
    forget(&[2], &[1]);
    assert_eq!(chat.left_numbers(), (vec![1, 12], vec![2]));
    chat.db
        .with_connection(|conn| shown(conn, HARNESS, "another", &[1], &[]))
        .unwrap();
    assert_eq!(chat.left_numbers(), (vec![1, 12], vec![2]));
    forget(&[1, 12], &[2]);
    let rows: i64 = chat.db.with_connection(|conn| {
        conn.query_row("SELECT count(*) FROM session_moved_numbers", [], |row| {
            row.get(0)
        })
        .unwrap()
    });
    assert_eq!(rows, 0, "an empty list leaves no row");
}
