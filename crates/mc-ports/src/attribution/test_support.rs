use super::{fact, insert, ContextDb, Purpose, SessionRef};

pub fn store() -> (tempfile::TempDir, ContextDb) {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    (dir, db)
}

/// Every stored fact: its place, body and when its event was acknowledged.
pub fn rows(db: &ContextDb) -> Vec<(i64, String, Option<i64>)> {
    db.with_connection(|conn| {
        conn.prepare("SELECT seq, body, published_at_ms FROM attribution_facts ORDER BY seq")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    })
}

pub fn head() -> SessionRef {
    SessionRef::new("broca", "pi", "ses_head")
}

pub fn child(name: &str) -> SessionRef {
    SessionRef::new("broca", "pi", format!("ses_head:mc-summary:{name}"))
}

pub fn summary() -> Purpose {
    Purpose::summary(&head(), Some("agent_alfonso"), Some("pj-a"))
}

/// Store the fact of `child` recorded at `at_ms`.
pub fn put(db: &ContextDb, child: &SessionRef, purpose: &Purpose, at_ms: i64) {
    let fact = fact(child, purpose, at_ms).unwrap();
    assert!(db.with_connection(|conn| insert(conn, &fact)).unwrap());
}

pub const MAX_BODY_BYTES: usize = super::MAX_BODY_BYTES;

pub fn put_in(conn: &rusqlite::Connection, child: &SessionRef, purpose: &Purpose, at_ms: i64) {
    let fact = fact(child, purpose, at_ms).unwrap();
    assert!(insert(conn, &fact).unwrap());
}
