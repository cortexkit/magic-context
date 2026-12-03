//! The module's record of who started a chat (`session_agent`) is written
//! once and never changed: it is the module's own fact, which can only keep
//! a chat stored when it names another agent than Entorhinal's list. If a
//! code path could rewrite it, a wrong answer could turn a live agent's chat
//! into a retired one's here.

use std::path::Path;

use cortexkit_role_compaction::read::SessionRef;

use crate::context_db::ContextDb;
use crate::retire::rows::{self, Role, Row};

/// A second record for the same chat, naming another agent or role, is
/// ignored: the first stays as it was.
#[test]
fn a_record_is_written_once_and_a_later_setup_does_not_change_it() {
    let conn = ContextDb::fresh_in_memory();
    let session = SessionRef::new("thalamus", "opencode", "ses_1");
    let row = |agent: &str, role: Role| Row {
        session: session.clone(),
        agent_id: agent.into(),
        role,
    };
    assert!(rows::insert(&conn, &row("agent-a", Role::Head), 5).unwrap());
    assert!(!rows::insert(&conn, &row("agent-b", Role::Delegated), 9).unwrap());
    let stored: (String, String, i64) = conn
        .query_row(
            "SELECT agent_id, role, first_seen_at FROM session_agent WHERE session = 'ses_1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(stored, ("agent-a".into(), "head".into(), 5));
}

/// Every statement of the module's own code that names `session_agent`
/// either reads it or adds a row with `INSERT OR IGNORE`. No statement
/// updates or deletes a row, replaces one, or puts a trigger on the table;
/// only the rollback of migration 114 drops the table as a whole, through
/// the migration's own table list.
#[test]
fn no_code_path_updates_or_deletes_the_record_of_who_started_a_chat() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    crate::embedded_text_tests::rust_sources(&root, &mut files);
    let writes = regex::Regex::new(
        r"(?is)\b(UPDATE(\s+OR\s+\w+)?|DELETE\s+FROM|REPLACE\s+INTO|INSERT\s+OR\s+REPLACE\s+INTO|(BEFORE|AFTER|INSTEAD\s+OF)\s+(INSERT|DELETE|UPDATE(\s+OF\s+[\w\s,]+)?)\s+ON|ALTER\s+TABLE|DROP\s+TABLE(\s+IF\s+EXISTS)?)\s+session_agent\b",
    )
    .unwrap();
    let inserts =
        regex::Regex::new(r"(?is)\bINSERT(\s+OR\s+(\w+))?\s+INTO\s+session_agent\b").unwrap();
    let upsert =
        regex::Regex::new(r"(?is)session_agent[^;]*ON\s+CONFLICT[^;]*DO\s+UPDATE").unwrap();
    let mut found = Vec::new();
    let mut added = 0;
    for file in files {
        let text = crate::embedded_text_tests::source_text(&file);
        let name = crate::embedded_text_tests::relative_name(&root, &file);
        for hit in writes.find_iter(&text) {
            found.push(format!("{name}: {}", hit.as_str()));
        }
        for hit in upsert.find_iter(&text) {
            found.push(format!("{name}: an upsert ({})", hit.as_str()));
        }
        for insert in inserts.captures_iter(&text) {
            added += 1;
            let how = insert.get(2).map(|how| how.as_str().to_ascii_uppercase());
            if how.as_deref() != Some("IGNORE") {
                found.push(format!("{name}: {}", &insert[0]));
            }
        }
    }
    assert!(
        found.is_empty(),
        "statements that change the record of who started a chat: {found:?}"
    );
    // The scan sees the one writer, so it would see a second.
    assert_eq!(added, 1, "the Setup record's INSERT OR IGNORE");
}
