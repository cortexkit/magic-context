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
    assert_eq!(findings.len(), 1);
    let text = format!("{:?}", findings[0]);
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
