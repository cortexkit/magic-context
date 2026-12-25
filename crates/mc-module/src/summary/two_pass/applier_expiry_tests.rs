//! A memory the second turn admits lives as long as its category in the
//! session's memory profile says.

use rusqlite::Connection;

use super::*;
use crate::memory_categories::Categories;
use crate::memory_context::ContextAnswer;
use crate::memory_levels::Authority;

const DAY_MS: i64 = 86_400_000;

/// The authority of a session with the bundled coding profile, whose
/// categories are replaced by those of `profile`.
fn authority(profile: &crate::memory_profile::Profile) -> Authority {
    let context = crate::memory_profile::resolve(
        &ContextAnswer::NotAnswering,
        &ContextAnswer::NotAnswering,
        &[],
    );
    let mut authority = Authority::from_context(&context).unwrap();
    authority.categories = Categories::of_profile(profile);
    authority
}

/// Admit `content` as a new memory under `tag`; its expiry.
fn admitted(
    conn: &mut Connection,
    authority: Option<&Authority>,
    tag: &str,
    content: &str,
) -> Option<i64> {
    let key = format!("expiry:{content}");
    let receipt = admit(
        conn,
        &Admission {
            key: &key,
            operation: "new",
            project: "pj-a",
            category: tag,
            content,
            source_session: "s1",
            memory_enabled: true,
            auto_promote: true,
            conflict_target: None,
            fact_id: 1,
            reservation: None,
            authority,
            owner: None,
            expires: None,
            line: None,
        },
    )
    .unwrap();
    assert_eq!(receipt.state, "applied", "{receipt:?}");
    conn.query_row(
        "SELECT expires_at FROM memories WHERE content = ?1",
        [content],
        |row| row.get(0),
    )
    .unwrap()
}

#[test]
fn a_new_memory_expires_when_its_category_in_the_profile_says() {
    let mut profile = crate::memory_profile::bundled_swe().unwrap();
    let id = profile.body["categories"]
        .as_array()
        .unwrap()
        .iter()
        .find(|category| category["tag"] == "CONSTRAINTS")
        .unwrap()["id"]
        .clone();
    profile.body["retention"]["category_ttl_ms"][id.as_str().unwrap()] = (30 * DAY_MS).into();
    let authority = authority(&profile);
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();

    let before = now_ms();
    let expires = admitted(
        &mut conn,
        Some(&authority),
        "CONSTRAINTS",
        "The vendor caps uploads at 5 MB.",
    );
    let after = now_ms();
    let expires = expires.expect("the profile gives constraints 30 days");
    assert!(
        (before + 30 * DAY_MS..=after + 30 * DAY_MS).contains(&expires),
        "{expires} is not 30 days from now"
    );
    // A category whose time the profile leaves open lives for good.
    assert_eq!(
        admitted(
            &mut conn,
            Some(&authority),
            "ARCHITECTURE",
            "Views are immutable."
        ),
        None
    );
}

/// The summarizer's merge rewrites one of its sources, which then ends when
/// the last of them would, unless the new text states a date itself.
#[test]
fn a_merge_ends_with_its_last_source_unless_its_text_states_a_date() {
    let (sooner, later) = (3_000_000_000_000_i64, 4_000_000_000_000_i64);
    let stated = super::super::envelope::end_of_date_ms("2090-05-01").unwrap();
    for (action, ends, date, expected) in [
        ("merge", vec![Some(sooner), Some(later)], None, Some(later)),
        ("merge", vec![Some(later), Some(sooner)], None, Some(later)),
        ("merge", vec![Some(sooner), None], None, None),
        ("merge", vec![None, Some(later)], None, None),
        (
            "merge",
            vec![Some(sooner), Some(later), Some(sooner)],
            None,
            Some(later),
        ),
        (
            "merge",
            vec![Some(sooner), None],
            Some("2090-05-01"),
            Some(stated),
        ),
        ("edit", vec![Some(sooner)], None, Some(sooner)),
    ] {
        let mut conn = crate::context_db::ContextDb::fresh_in_memory();
        let mut expected_sources = Vec::new();
        for (index, end) in ends.iter().enumerate() {
            let content = format!("Uploads are capped, note {index}.");
            admitted(&mut conn, None, "CONSTRAINTS", &content);
            let id: i64 = conn
                .query_row("SELECT MAX(id) FROM memories", [], |row| row.get(0))
                .unwrap();
            conn.execute(
                "UPDATE memories SET expires_at = ?2 WHERE id = ?1",
                params![id, end],
            )
            .unwrap();
            let revision = get_memory(&conn, id).unwrap().unwrap().revision;
            expected_sources.push((id, revision));
        }
        let survivor = expected_sources[0].0;
        let receipt = commit_revision(
            &mut conn,
            &Revision {
                key: "merge-end".into(),
                action: action.into(),
                project: "pj-a".into(),
                workspace: None,
                survivor,
                expected: expected_sources,
                final_text: "Uploads are capped at 5 MB.".into(),
                changes: Vec::new(),
                added: Vec::new(),
                expires: date.map(str::to_owned),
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
        .unwrap();
        assert_eq!(receipt.state, "applied", "{receipt:?}");
        let end: Option<i64> = conn
            .query_row(
                "SELECT expires_at FROM memories WHERE id = ?1",
                [survivor],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(end, expected, "{action}, {ends:?}, {date:?}");
    }
}

#[test]
fn a_coding_session_keeps_its_memories_for_good() {
    // The bundled coding profile gives none of its categories an end, so a
    // session without a memory context admits memories that never expire.
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    for category in Categories::bundled().facts() {
        assert_eq!(category.ttl_ms, None, "{}", category.tag);
        let content = format!("A fact about {}.", category.tag);
        assert_eq!(admitted(&mut conn, None, &category.tag, &content), None);
    }
}
