use super::*;

pub fn safety(conn: &Connection, id: i64) -> (Option<i64>, i64) {
    conn.query_row(
        "SELECT safety_critical, importance FROM memories WHERE id = ?1 AND status = 'active'",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

pub const PROJECT: &str = "pj-a";
const TAG: &str = "CONSTRAINTS";

pub fn admission<'a>(key: &'a str, content: &'a str) -> Admission<'a> {
    Admission {
        key,
        operation: "new",
        project: PROJECT,
        category: TAG,
        content,
        source_session: "s1",
        memory_enabled: true,
        auto_promote: true,
        conflict_target: None,
        fact_id: 1,
        reservation: None,
        authority: None,
        owner: None,
        expires: None,
        line: None,
    }
}

/// Admit `content` as a new memory; its id.
pub fn memory(conn: &mut Connection, content: &str) -> i64 {
    let receipt = admit(conn, &admission(&format!("admit:{content}"), content)).unwrap();
    assert_eq!(receipt.inserted, Some(true), "{receipt:?}");
    receipt.memory_id.unwrap()
}

/// `action` over `ids` (the first one is the one it keeps or replaces),
/// leaving `text`.
pub fn revision(conn: &Connection, action: &str, ids: &[i64], text: &str) -> Revision {
    Revision {
        key: format!("{action}:{text}"),
        action: action.into(),
        project: PROJECT.into(),
        workspace: None,
        survivor: ids[0],
        expected: ids
            .iter()
            .map(|id| (*id, get_memory(conn, *id).unwrap().unwrap().revision))
            .collect(),
        final_text: text.into(),
        changes: Vec::new(),
        added: Vec::new(),
        expires: None,
    }
}

pub const NOTHING_KEPT: Plan = Plan {
    checks: Vec::new(),
    kept: Vec::new(),
    spans: Vec::new(),
};

/// Commit [`revision`].
pub fn revise(
    conn: &mut Connection,
    action: &str,
    ids: &[i64],
    text: &str,
) -> Result<Receipt, Error> {
    let revision = revision(conn, action, ids, text);
    commit_revision(conn, &revision, &NOTHING_KEPT, 1, None, None, None)
}

pub fn stored(conn: &Connection, id: i64) -> (String, String, i64) {
    let row = get_memory(conn, id).unwrap().unwrap();
    (row.content, row.status, row.revision)
}

pub fn end(conn: &Connection, id: i64) -> Option<i64> {
    conn.query_row(
        "SELECT expires_at FROM memories WHERE id = ?1",
        [id],
        |row| row.get(0),
    )
    .unwrap()
}
