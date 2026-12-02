//! The doctor's finding for chats of a retired agent left stored names the
//! tables a store holds that this build does not know.

use rusqlite::Connection;

fn store(dir: &std::path::Path) -> Connection {
    crate::retire::tests::fixture_tests::store(dir)
}

#[test]
fn the_left_stored_finding_names_the_unknown_tables_of_both_stores() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    conn.execute_batch(
        "CREATE TABLE summary_quotes (compartment_id INTEGER, quote TEXT);
         INSERT INTO retire_chats (session, agent_id, state, reason, state_at)
             VALUES ('ses_a', 'agent-a', 'left_stored', 'store_not_known', 1),
                    ('ses_b', 'agent-a', 'left_stored', 'held_by_another', 1);",
    )
    .unwrap();
    let mut findings = Vec::new();
    super::retire_left_stored(&conn, &["Future_Notes".to_owned()], &mut findings).unwrap();
    // The store's unknown tables are a finding of their own, and the chats
    // left stored for them name them too.
    assert_eq!(findings.len(), 2);
    let store = format!("{:?}", findings[0]);
    assert!(store.contains("retire.store_not_known"), "{store}");
    assert!(store.contains("context.summary_quotes"), "{store}");
    assert!(store.contains("sessions.future_notes"), "{store}");
    let text = format!("{:?}", findings[1]);
    assert!(text.contains("context.summary_quotes"), "{text}");
    assert!(text.contains("sessions.future_notes"), "{text}");
    assert!(text.contains("unknown_table_1_code"), "{text}");
}

/// Chats left stored for other reasons name no tables, and a store whose
/// historic leftover tables are all known names none either.
#[test]
fn the_left_stored_finding_names_no_table_without_an_unknown_table_reason() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    crate::retire::tests::fixture_tests::add_legacy_tables(&conn);
    conn.execute(
        "INSERT INTO retire_chats (session, agent_id, state, reason, state_at)
             VALUES ('ses_b', 'agent-a', 'left_stored', 'held_by_another', 1)",
        [],
    )
    .unwrap();
    let mut findings = Vec::new();
    super::retire_left_stored(&conn, &[], &mut findings).unwrap();
    let text = format!("{:?}", findings[0]);
    assert!(!text.contains("unknown_table_1_code"), "{text}");
    assert!(crate::retire::decide::unknown_tables(&conn)
        .unwrap()
        .is_empty());
}

/// A parked delete is reported, and so are moved chats that hold nothing
/// here, apart from the chats left stored.
#[test]
fn a_parked_delete_and_moved_chats_with_nothing_here_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    conn.execute_batch(
        "INSERT INTO retire_chats (session, agent_id, state, state_at)
             VALUES ('ses_p', 'agent-a', 'parked', 1);
         INSERT INTO retire_refs (ref_kind, ref, found, seen_at)
             VALUES ('pi-session', 'r1', 'nothing_stored_here', 1),
                    ('pi-session', 'r2', 'journal_unreadable', 1);",
    )
    .unwrap();
    let mut findings = Vec::new();
    super::retire_left_stored(&conn, &[], &mut findings).unwrap();
    let text = format!("{findings:?}");
    assert!(text.contains("retire.parked"), "{text}");
    assert!(text.contains("retire.moved_chats_not_here"), "{text}");
    assert!(text.contains("nothing_stored_here"), "{text}");
    assert!(!text.contains("retire.left_stored"), "{text}");
}

/// The module's last recorded observation of a list member this build does
/// not know is reported with the member's place and when it was first seen;
/// with nothing recorded there is no such finding.
#[test]
fn an_unknown_list_member_the_module_recorded_is_reported_with_its_place_and_time() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    let mut findings = Vec::new();
    super::retire_left_stored(&conn, &[], &mut findings).unwrap();
    assert!(!format!("{findings:?}").contains("retire.list_member_unknown"));
    crate::retire::rows::note_unknown_member(
        &conn,
        "result.chats[3].New_Member",
        1_700_000_000_000,
    )
    .unwrap();
    let mut findings = Vec::new();
    super::retire_left_stored(&conn, &[], &mut findings).unwrap();
    assert_eq!(findings.len(), 1);
    let text = format!("{:?}", findings[0]);
    assert!(text.contains("retire.list_member_unknown"), "{text}");
    assert!(text.contains("Warning"), "{text}");
    assert!(text.contains("last recorded observation"), "{text}");
    assert!(
        text.contains("has a member this build does not know"),
        "{text}"
    );
    assert!(text.contains("result.chats-3-.new_member"), "{text}");
    assert!(text.contains("1700000000000"), "{text}");
}
