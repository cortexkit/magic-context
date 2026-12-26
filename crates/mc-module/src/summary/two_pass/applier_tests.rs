//! What the summarizer's second turn writes: the memory it admits a fact as,
//! and the memories it rewrites, merges and replaces.

use super::*;

const PROJECT: &str = "pj-a";
const TAG: &str = "CONSTRAINTS";

fn admission<'a>(key: &'a str, content: &'a str) -> Admission<'a> {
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
fn memory(conn: &mut Connection, content: &str) -> i64 {
    let receipt = admit(conn, &admission(&format!("admit:{content}"), content)).unwrap();
    assert_eq!(receipt.inserted, Some(true), "{receipt:?}");
    receipt.memory_id.unwrap()
}

/// Commit `action` over `ids` (the first one is the one it keeps or
/// replaces), leaving `text`.
fn revise(conn: &mut Connection, action: &str, ids: &[i64], text: &str) -> Result<Receipt, Error> {
    let expected = ids
        .iter()
        .map(|id| (*id, get_memory(conn, *id).unwrap().unwrap().revision))
        .collect();
    commit_revision(
        conn,
        &Revision {
            key: format!("{action}:{text}"),
            action: action.into(),
            project: PROJECT.into(),
            workspace: None,
            survivor: ids[0],
            expected,
            final_text: text.into(),
            changes: Vec::new(),
            added: Vec::new(),
            expires: None,
        },
        &Plan {
            checks: Vec::new(),
            kept: Vec::new(),
            spans: Vec::new(),
        },
        1,
        None,
        None,
        None,
    )
}

fn safety(conn: &Connection, id: i64) -> (Option<i64>, i64) {
    conn.query_row(
        "SELECT safety_critical, importance FROM memories WHERE id = ?1 AND status = 'active'",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

#[test]
fn a_revision_of_a_safety_rule_leaves_a_safety_rule() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    let kept = memory(&mut conn, "Ask before a push.");
    let rule = memory(&mut conn, "Never push without asking.");
    conn.execute(
        "UPDATE memories SET safety_critical = 1, importance = 95 WHERE id = ?1",
        [rule],
    )
    .unwrap();
    let receipt = revise(&mut conn, "merge", &[kept, rule], "Ask before any push.").unwrap();
    assert_eq!(receipt.memory_id, Some(kept), "{receipt:?}");
    assert_eq!(safety(&conn, kept), (Some(1), 80));

    let receipt = revise(&mut conn, "replaces", &[kept], "Ask before each push.").unwrap();
    let replacement = receipt.memory_id.unwrap();
    assert_ne!(replacement, kept);
    assert_eq!(safety(&conn, replacement), (Some(1), 80));

    // A replacement of an ordinary memory starts at the importance of a new
    // one, whatever the old one had.
    let ordinary = memory(&mut conn, "Builds run on Linux.");
    conn.execute(
        "UPDATE memories SET safety_critical = 0, importance = 90 WHERE id = ?1",
        [ordinary],
    )
    .unwrap();
    let receipt = revise(&mut conn, "replaces", &[ordinary], "Builds run on macOS.").unwrap();
    assert_eq!(safety(&conn, receipt.memory_id.unwrap()), (Some(0), 50));
}
