//! Saving the text of a memory that has passed its end date shows that memory
//! again: its row still holds the text's place, so no second one can.

use super::*;
use crate::context_db::ContextDb;

const DAY_MS: i64 = 86_400_000;

const WHO: Writer<'static> = Writer {
    harness: "opencode",
    session: "s1",
    project: "pj-a",
    authority: None,
    line: None,
};

/// A project writer whose profile ends its constraints after 30 days.
fn authority() -> crate::memory_levels::Authority {
    let mut profile = crate::memory_profile::bundled_swe().unwrap();
    profile.body["retention"]["category_ttl_ms"]["swe:constraints"] = (30 * DAY_MS).into();
    let unanswered = crate::memory_context::ContextAnswer::NotAnswering;
    let context = crate::memory_profile::resolve(&unanswered, &unanswered, &[]);
    let mut authority = crate::memory_levels::Authority::from_context(&context).unwrap();
    authority.categories = crate::memory_categories::Categories::of_profile(&profile);
    authority
}

fn write(conn: &mut Connection, who: &Writer) -> i64 {
    save(conn, who, "CONSTRAINTS", "Uploads are capped at 5 MB.")
        .unwrap()
        .memory_id
        .unwrap()
}

fn end(conn: &Connection, id: i64) -> Option<i64> {
    conn.query_row(
        "SELECT expires_at FROM memories WHERE id = ?1",
        [id],
        |row| row.get(0),
    )
    .unwrap()
}

fn set_end(conn: &Connection, id: i64, end: i64) {
    conn.execute(
        "UPDATE memories SET expires_at = ?2 WHERE id = ?1",
        params![id, end],
    )
    .unwrap();
}

fn listed(conn: &mut Connection) -> bool {
    crate::memory_tool::run(conn, &WHO, &json!({"action": "list"}))
        .unwrap()
        .contains("Uploads are capped")
}

fn found(conn: &Connection) -> bool {
    let owners = crate::search::sources::MemoryOwners {
        project: Some("pj-a"),
        workspace: None,
        agent: None,
        reader: &Default::default(),
    };
    !crate::search::sources::searchable_memories(conn, owners)
        .unwrap()
        .is_empty()
}

#[test]
fn saving_a_memory_that_ended_shows_it_again_and_can_be_undone() {
    let mut conn = ContextDb::fresh_in_memory();
    let id = write(&mut conn, &WHO);
    let ended = now_ms() - 1;
    set_end(&conn, id, ended);
    assert!(!found(&conn));
    assert_eq!(write(&mut conn, &WHO), id);
    assert_eq!(end(&conn, id), None);
    assert!(found(&conn) && listed(&mut conn));
    let row = get_memory(&conn, id).unwrap().unwrap();
    assert_eq!((row.revision, row.seen_count), (2, 2));

    let entry = person::entry(&conn, id, 2).unwrap().unwrap();
    assert_eq!(entry.before.as_ref().unwrap()["expiresAt"], json!(ended));
    let owner = person::OwnerRef {
        level: "project".into(),
        owner_id: "pj-a".into(),
    };
    let target = person::Target { id, revision: 2 };
    person::undo(&mut conn, &owner, target, &entry).unwrap();
    assert_eq!(end(&conn, id), Some(ended));
}

/// It ends when a new memory of the category would.
#[test]
fn a_memory_shown_again_ends_when_its_category_says() {
    let authority = authority();
    let who = Writer {
        authority: Some(&authority),
        ..WHO
    };
    let mut conn = ContextDb::fresh_in_memory();
    let id = write(&mut conn, &who);
    set_end(&conn, id, 1);
    let before = now_ms();
    assert_eq!(write(&mut conn, &who), id);
    let after = now_ms();
    let end = end(&conn, id).expect("constraints end after 30 days");
    assert!(
        (before + 30 * DAY_MS..=after + 30 * DAY_MS).contains(&end),
        "{end}"
    );
}

/// A memory that is still shown keeps its end date and its revision: the
/// save only counts it as seen.
#[test]
fn saving_a_memory_that_has_not_ended_only_counts_it() {
    let mut conn = ContextDb::fresh_in_memory();
    let id = write(&mut conn, &WHO);
    let later = now_ms() + DAY_MS;
    set_end(&conn, id, later);
    assert_eq!(write(&mut conn, &WHO), id);
    assert_eq!(end(&conn, id), Some(later));
    let row = get_memory(&conn, id).unwrap().unwrap();
    assert_eq!((row.revision, row.seen_count), (1, 2));
    assert!(person::entry(&conn, id, 1).unwrap().is_none());
}
