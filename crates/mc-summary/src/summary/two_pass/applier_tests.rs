//! What the summarizer's second turn writes: the memory it admits a fact as,
//! and the memories it rewrites, merges and replaces.

use super::test_support::*;
use super::*;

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
