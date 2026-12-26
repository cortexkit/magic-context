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

fn stored(conn: &Connection, id: i64) -> (String, String, i64) {
    let row = get_memory(conn, id).unwrap().unwrap();
    (row.content, row.status, row.revision)
}

/// Another live memory already has the text a revision would write. Only
/// that decision is refused, naming the memory, and nothing changes.
#[test]
fn a_revision_that_repeats_another_memory_is_refused_alone() {
    for action in ["edit", "replaces", "merge"] {
        let mut conn = crate::context_db::ContextDb::fresh_in_memory();
        let first = memory(&mut conn, "Uploads are capped at 5 MB.");
        let second = memory(&mut conn, "Uploads have a size cap.");
        let other = memory(&mut conn, "Uploads are capped at 10 MB.");
        let ids = [first, second];
        let sources = if action == "merge" {
            &ids[..]
        } else {
            &ids[..1]
        };
        let before = [first, second, other].map(|id| stored(&conn, id));
        // It repeats the other one in all but case and spacing.
        let receipt = revise(&mut conn, action, sources, "uploads are  capped at 10 MB.").unwrap();
        assert_eq!(
            (receipt.state.as_str(), receipt.reason.as_str()),
            ("decided_pending", TEXT_REPEATS),
            "{action}"
        );
        assert_eq!(receipt.memory_id, Some(other), "{action}");
        let after = [first, second, other].map(|id| stored(&conn, id));
        assert_eq!(after, before, "{action}");
        let rows: i64 = conn
            .query_row("SELECT count(*) FROM memories", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 3, "{action}");
    }
}

/// An archived memory, or one of another category, with the text is no
/// repeat.
#[test]
fn a_revision_may_take_the_text_of_an_archived_or_differently_filed_memory() {
    for change in [
        "status = 'archived'",
        "category = 'swe:architecture', origin_category = 'ARCHITECTURE'",
    ] {
        let mut conn = crate::context_db::ContextDb::fresh_in_memory();
        let first = memory(&mut conn, "Uploads are capped at 5 MB.");
        let other = memory(&mut conn, "Uploads are capped at 10 MB.");
        conn.execute(
            &format!("UPDATE memories SET {change} WHERE id = ?1"),
            [other],
        )
        .unwrap();
        let receipt = revise(&mut conn, "edit", &[first], "Uploads are capped at 10 MB.").unwrap();
        assert_eq!(receipt.state, "applied", "{change}");
    }
}

/// The text a revision writes may be one of its own sources' texts: the
/// source it replaces, in other case or spacing, or one it merges away.
#[test]
fn a_revision_may_take_the_text_of_a_memory_it_archives() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    let first = memory(&mut conn, "uploads are capped at 5 MB.");
    let receipt = revise(
        &mut conn,
        "replaces",
        &[first],
        "Uploads are capped at 5 MB.",
    )
    .unwrap();
    assert_eq!(receipt.state, "applied", "{receipt:?}");
    let replacement = receipt.memory_id.unwrap();
    assert_ne!(replacement, first);
    let archived = get_memory(&conn, first).unwrap().unwrap();
    assert_eq!(
        (archived.status.as_str(), archived.revision),
        ("archived", 2)
    );
    assert_eq!(archived.superseded_by_memory_id, Some(replacement));

    let second = memory(&mut conn, "Uploads have a size cap of 5 MB.");
    let text = "Uploads have a size cap of 5 MB.";
    let receipt = revise(&mut conn, "merge", &[replacement, second], text).unwrap();
    assert_eq!(receipt.memory_id, Some(replacement), "{receipt:?}");
    assert_eq!(
        stored(&conn, replacement),
        (text.into(), "active".into(), 2)
    );
    let archived = get_memory(&conn, second).unwrap().unwrap();
    assert_eq!(archived.status, "archived");
    assert_eq!(archived.superseded_by_memory_id, Some(replacement));
}

fn end(conn: &Connection, id: i64) -> Option<i64> {
    conn.query_row(
        "SELECT expires_at FROM memories WHERE id = ?1",
        [id],
        |row| row.get(0),
    )
    .unwrap()
}

/// The summarizer learns a fact again after its memory's end date. The row
/// still holds the text, so it is shown again, until the date the fact states
/// or for good, and undo history keeps the old end.
#[test]
fn a_fact_whose_memory_has_ended_shows_it_again() {
    let text = "Uploads are capped at 5 MB.";
    let stated = super::super::envelope::end_of_date_ms("2090-05-01").unwrap();
    for (date, expected) in [(None, None), (Some("2090-05-01"), Some(stated))] {
        let mut conn = crate::context_db::ContextDb::fresh_in_memory();
        let id = memory(&mut conn, text);
        conn.execute("UPDATE memories SET expires_at = 1 WHERE id = ?1", [id])
            .unwrap();
        let again = Admission {
            expires: date,
            ..admission("again", text)
        };
        let receipt = admit(&mut conn, &again).unwrap();
        assert_eq!(
            (receipt.reason.as_str(), receipt.memory_id),
            ("live_match", Some(id))
        );
        assert_eq!(end(&conn, id), expected);
        let entry = crate::memory_writes::person::entry(&conn, id, 2)
            .unwrap()
            .unwrap();
        assert_eq!(entry.before.unwrap()["expiresAt"], json!(1));
        assert_eq!(entry.after["expiresAt"], json!(expected));
    }
}

/// The keeper gave the memory a dated end, which passed. The fact learned
/// again holds without the condition, also when it states an end of its own.
#[test]
fn a_fact_shown_again_no_longer_names_the_end_that_passed() {
    use crate::memory_writes::save_ended_tests::{keeper_ends, shown};
    let text = "Uploads are capped at 5 MB.";
    for date in [None, Some("2090-05-01")] {
        let mut conn = crate::context_db::ContextDb::fresh_in_memory();
        let id = memory(&mut conn, text);
        keeper_ends(&mut conn, id, "The new gateway ships", Some("2020-01-05"));
        let again = Admission {
            expires: date,
            ..admission("again", text)
        };
        assert_eq!(admit(&mut conn, &again).unwrap().memory_id, Some(id));
        let read = shown(&conn, PROJECT, "uploads capped");
        assert_eq!(read.matches(text).count(), 2, "{read}");
        assert!(!read.contains("until:"), "{read}");
    }
}

/// A memory that is still shown keeps the end it has when the fact is seen
/// again.
#[test]
fn a_fact_whose_memory_has_not_ended_leaves_its_end() {
    let text = "Uploads are capped at 5 MB.";
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    let id = memory(&mut conn, text);
    let later = now_ms() + 86_400_000;
    conn.execute(
        "UPDATE memories SET expires_at = ?2 WHERE id = ?1",
        params![id, later],
    )
    .unwrap();
    let again = Admission {
        expires: Some("2090-05-01"),
        ..admission("again", text)
    };
    admit(&mut conn, &again).unwrap();
    assert_eq!(end(&conn, id), Some(later));
}
