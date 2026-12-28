use crate::memory_profile::visibility::Reader;
use crate::summary::two_pass::applier::{admit, test_support::*, Admission};
use crate::summary::two_pass::applier::{commit_revision, commit_revision_as, TEXT_REPEATS};
use crate::summary::two_pass::text::lifecycle_text_hash;
use crate::summary::two_pass::{
    envelope,
    gates::{Operand, Plan, Revision},
};
use mc_db::memory_writes::get_memory;
use rusqlite::params;
use rusqlite::Connection;
use serde_json::json;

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

/// The memory shown again ends as any survivor does: when the last source
/// would, or on the date the text states. Sources that have ended themselves
/// give it no end, because that would hide it at once.
#[test]
fn an_ended_memory_shown_by_a_revision_takes_the_end_of_the_sources() {
    let (sooner, later) = (3_000_000_000_000_i64, 4_000_000_000_000_i64);
    let stated = envelope::end_of_date_ms("2090-05-01").unwrap();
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
        kept: vec![Operand {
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
