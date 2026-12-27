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

/// `action` over `ids` (the first one is the one it keeps or replaces),
/// leaving `text`.
fn revision(conn: &Connection, action: &str, ids: &[i64], text: &str) -> Revision {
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

const NOTHING_KEPT: Plan = Plan {
    checks: Vec::new(),
    kept: Vec::new(),
    spans: Vec::new(),
};

/// Commit [`revision`].
fn revise(conn: &mut Connection, action: &str, ids: &[i64], text: &str) -> Result<Receipt, Error> {
    let revision = revision(conn, action, ids, text);
    commit_revision(conn, &revision, &NOTHING_KEPT, 1, None, None, None)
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

const CAP: &str = "Uploads are capped at 10 MB.";

/// Two memories a revision may take as sources, and one with the text
/// [`CAP`] that the dreamer's keeper task gave an end, which has passed.
fn sources_and_an_ended_repeat(conn: &mut Connection) -> ([i64; 2], i64) {
    let sources = ["The size cap is 5 MB.", "There is a size cap."].map(|text| memory(conn, text));
    let ended = memory(conn, CAP);
    crate::db_joined_tests::save_ended_tests::keeper_ends(
        conn,
        ended,
        "The new gateway ships",
        Some("2020-01-05"),
    );
    (sources, ended)
}

/// The memory with the revision's text has ended, so no reader sees it. A
/// refusal would keep the old text in the memory block and the right one out
/// of it for good. It is shown again, and the sources make way for it, in one
/// decision that can be undone.
#[test]
fn a_revision_that_repeats_an_ended_memory_shows_it_in_place_of_the_sources() {
    use crate::memory_writes::person;
    for action in ["edit", "replaces", "merge"] {
        let mut conn = crate::context_db::ContextDb::fresh_in_memory();
        let (sources, ended) = sources_and_an_ended_repeat(&mut conn);
        let sources = &sources[..if action == "merge" { 2 } else { 1 }];
        let old_end = end(&conn, ended).unwrap();
        // It repeats the ended one in all but case and spacing.
        let receipt = revise(&mut conn, action, sources, "uploads are  capped at 10 MB.").unwrap();
        assert_eq!(
            (receipt.state.as_str(), receipt.memory_id),
            ("applied", Some(ended)),
            "{action}: {receipt:?}"
        );
        assert_eq!(end(&conn, ended), None, "{action}");
        assert_eq!(stored(&conn, ended), (CAP.into(), "active".into(), 3));
        let read =
            crate::db_joined_tests::save_ended_tests::shown(&conn, PROJECT, "uploads capped");
        assert_eq!(read.matches(CAP).count(), 2, "{action}: {read}");
        assert!(!read.contains("until:"), "{action}: {read}");
        assert!(!read.contains("The size cap is 5 MB."), "{action}: {read}");
        for source in sources {
            let source = get_memory(&conn, *source).unwrap().unwrap();
            assert_eq!(
                (source.status.as_str(), source.superseded_by_memory_id),
                ("archived", Some(ended)),
                "{action}"
            );
        }
        let rows: i64 = conn
            .query_row("SELECT count(*) FROM memories", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 3, "{action}");

        // Each memory's history names the same decision, and an undo of it
        // brings the source back and hides the other one again.
        let owner = person::OwnerRef {
            level: "project".into(),
            owner_id: PROJECT.into(),
        };
        for id in sources.iter().chain([&ended]) {
            let revision = get_memory(&conn, *id).unwrap().unwrap().revision;
            let entry = person::entry(&conn, *id, revision).unwrap().unwrap();
            assert_eq!(entry.key, format!("{action}:uploads are  capped at 10 MB."));
            let target = person::Target { id: *id, revision };
            person::undo(&mut conn, &owner, target, &entry).unwrap();
            assert_eq!(get_memory(&conn, *id).unwrap().unwrap().status, "active");
        }
        assert_eq!(end(&conn, ended), Some(old_end), "{action}");
        for source in sources {
            assert_eq!(
                get_memory(&conn, *source)
                    .unwrap()
                    .unwrap()
                    .superseded_by_memory_id,
                None,
                "{action}"
            );
        }
    }
}

/// The memory shown again ends as any survivor does: when the last source
/// would, or on the date the text states. Sources that have ended themselves
/// give it no end, because that would hide it at once.
#[test]
fn an_ended_memory_shown_by_a_revision_takes_the_end_of_the_sources() {
    let (sooner, later) = (3_000_000_000_000_i64, 4_000_000_000_000_i64);
    let stated = super::super::envelope::end_of_date_ms("2090-05-01").unwrap();
    for (action, ends, date, expected) in [
        ("edit", [Some(sooner), None], None, Some(sooner)),
        ("replaces", [Some(sooner), None], None, Some(sooner)),
        ("merge", [Some(sooner), Some(later)], None, Some(later)),
        ("merge", [Some(sooner), None], None, None),
        ("merge", [Some(1), Some(2)], None, None),
        ("edit", [None, None], Some("2090-05-01"), Some(stated)),
    ] {
        let mut conn = crate::context_db::ContextDb::fresh_in_memory();
        let (sources, ended) = sources_and_an_ended_repeat(&mut conn);
        for (id, end) in sources.iter().zip(ends) {
            conn.execute(
                "UPDATE memories SET expires_at = ?2 WHERE id = ?1",
                params![id, end],
            )
            .unwrap();
        }
        let sources = &sources[..if action == "merge" { 2 } else { 1 }];
        let revision = Revision {
            expires: date.map(str::to_owned),
            ..revision(&conn, action, sources, CAP)
        };
        let receipt =
            commit_revision(&mut conn, &revision, &NOTHING_KEPT, 1, None, None, None).unwrap();
        assert_eq!(receipt.memory_id, Some(ended), "{receipt:?}");
        assert_eq!(end(&conn, ended), expected, "{action}, {ends:?}, {date:?}");
    }
}

/// A safety rule that is shown again is still one, and keeps the evidence for
/// its text next to what the sources kept.
#[test]
fn an_ended_memory_shown_by_a_revision_keeps_its_protection_and_evidence() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    let (sources, ended) = sources_and_an_ended_repeat(&mut conn);
    conn.execute(
        "UPDATE memories SET safety_critical = (id = ?1), importance = 90",
        [ended],
    )
    .unwrap();
    let evidence = |conn: &Connection, id: i64, revision: i64, value: &str| {
        conn.execute(
            "INSERT INTO memory_clause_evidence VALUES (?1, ?2, 0, ?3, ?4)",
            params![
                id,
                revision,
                lifecycle_text_hash(CAP),
                json!([value]).to_string()
            ],
        )
        .unwrap();
    };
    evidence(&conn, ended, 2, "its own");
    evidence(&conn, sources[0], 1, "the source's");
    let revision = revision(&conn, "edit", &sources[..1], CAP);
    let plan = Plan {
        kept: vec![super::super::gates::Operand {
            id: "kept".into(),
            text: CAP.into(),
        }],
        ..NOTHING_KEPT
    };
    let receipt = commit_revision(&mut conn, &revision, &plan, 1, None, None, None).unwrap();
    assert_eq!(receipt.memory_id, Some(ended), "{receipt:?}");
    assert_eq!(safety(&conn, ended), (Some(1), 90));
    let kept: String = conn
        .query_row(
            "SELECT evidence_json FROM memory_clause_evidence WHERE memory_id = ?1 AND revision = 3",
            [ended],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(kept, json!(["its own"]).to_string());
}

/// A sensitive memory this session may not see can't stand in for the ones it
/// sees, so the decision is refused and those stay.
#[test]
fn a_revision_that_repeats_an_ended_memory_hidden_from_its_session_is_refused() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    let (sources, ended) = sources_and_an_ended_repeat(&mut conn);
    conn.execute("UPDATE memories SET sensitive = 1 WHERE id = ?1", [ended])
        .unwrap();
    let before = [sources[0], ended].map(|id| stored(&conn, id));
    let revision = revision(&conn, "edit", &sources[..1], CAP);
    let tx = conn.transaction().unwrap();
    let receipt = commit_revision_as(
        &tx,
        &revision,
        &NOTHING_KEPT,
        1,
        None,
        None,
        None,
        Some(&Reader::default()),
    )
    .unwrap();
    tx.commit().unwrap();
    assert_eq!(
        (receipt.reason.as_str(), receipt.memory_id),
        (TEXT_REPEATS, Some(ended))
    );
    assert_eq!([sources[0], ended].map(|id| stored(&conn, id)), before);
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
    use crate::db_joined_tests::save_ended_tests::{keeper_ends, shown};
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
