//! One closed predicate for every reader, and the quotes of a deleted chat
//! followed through restores of the revisions that kept them.

use rusqlite::{params, Connection};
use serde_json::json;

use super::fixture_tests::{store, PROJECT};
use crate::retire::rows;
use crate::retire::scrub::{evidence_rows, scrub_history, scrub_journal, Material, RestoreEdges};

/// Every non-test source file of the module, with its path below `src`
/// (components joined with `/`) and its text with LF line ends.
fn sources() -> Vec<(String, String)> {
    let mut found = Vec::new();
    for root in crate::embedded_text_tests::shipped_source_roots() {
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                if !name.ends_with(".rs") || name.ends_with("_tests.rs") || name == "tests.rs" {
                    continue;
                }
                found.push((
                    crate::embedded_text_tests::relative_name(&root, &path),
                    crate::embedded_text_tests::source_text(&path),
                ));
            }
        }
    }
    found
}

/// A query that lists the closed states itself can drift from the others
/// (one once left `parked` out, and a parked chat's rows reached a model).
/// Every query builds the list from `mc_db::closed_chats` or the migration
/// that defines the states; the schema's CHECK of every state is not a query.
#[test]
fn no_query_spells_its_own_list_of_closed_states() {
    let listing =
        regex::Regex::new(r"'(deleting|deleted|parked)'\s*,\s*'(deleting|deleted|parked)'")
            .unwrap();
    let mut spelled = Vec::new();
    for (path, text) in sources() {
        for (n, line) in text.lines().enumerate() {
            if !listing.is_match(line) || line.contains("'left_stored'") {
                continue;
            }
            if (path == "context_migrations_114.rs" && line.contains("const CLOSED_STATES"))
                || (path == "closed_chats.rs" && line.contains("const UNFINISHED_DELETE_STATES"))
            {
                continue;
            }
            spelled.push(format!("{path}:{}: {}", n + 1, line.trim()));
        }
    }
    assert!(spelled.is_empty(), "{spelled:#?}");
}

#[test]
fn a_chat_is_closed_when_it_is_deleting_deleted_or_parked() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    for (session, state, reason) in [
        ("ses_deleting", "deleting", None),
        ("ses_deleted", "deleted", None),
        ("ses_parked", "parked", None),
        ("ses_left", "left_stored", Some("held_by_another")),
    ] {
        conn.execute(
            "INSERT INTO retire_chats (session, agent_id, state, reason, state_at) VALUES (?1, 'a', ?2, ?3, 1)",
            params![session, state, reason],
        )
        .unwrap();
    }
    for (session, closed) in [
        ("ses_deleting", true),
        ("ses_deleted", true),
        ("ses_parked", true),
        ("ses_left", false),
        ("ses_unknown", false),
    ] {
        assert_eq!(
            rows::closed_chat(&conn, session).unwrap(),
            closed,
            "{session}"
        );
    }
}

fn receipt(conn: &Connection, key: &str, fact: Option<i64>) {
    conn.execute(
        "INSERT INTO memory_decision_receipts (decision_key, project_path, fact_id, receipt_json, resolved_at)
         VALUES (?1, ?2, ?3, '{}', 1)",
        params![key, PROJECT, fact],
    )
    .unwrap();
}

fn history(conn: &Connection, key: &str, evidence: &serde_json::Value, revision: i64) {
    conn.execute(
        "INSERT INTO memory_history (memory_id, revision, previous_text, after_text, before_json, after_json,
                                     applied_at, reason, evidence_json, source_ids_json, decision_key)
         VALUES (501, ?3, 'Before.', 'After.', '{}', '{}', 1, 'edit', ?2, '[501]', ?1)",
        params![key, evidence.to_string(), revision],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_journal (project_path, decision_key, operation, receipt_json, applied_at,
                                     before_json, after_json)
         VALUES (?1, ?2, 'edit', '{}', 1, ?3, ?3)",
        params![PROJECT, key, json!({"evidence": evidence}).to_string()],
    )
    .unwrap();
}

#[test]
fn a_delete_round_reuses_its_journal_scan_and_finds_restores_written_between_chats() {
    use std::sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    };

    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    receipt(&conn, "first", Some(42));
    receipt(&conn, "second", Some(43));
    history(&conn, "first", &json!([{"text":"first quote"}]), 1);
    history(&conn, "second", &json!([{"text":"second quote"}]), 2);
    conn.execute_batch("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<10000)
        INSERT INTO memory_journal(project_path,decision_key,operation,receipt_json,applied_at,before_json,after_json)
        SELECT 'other','other'||i,'edit','{}',1,'{}','{}' FROM n").unwrap();
    let mut restores = RestoreEdges::default();
    let steps = Arc::new(AtomicU64::new(0));
    let count = steps.clone();
    conn.progress_handler(
        100,
        Some(move || {
            count.fetch_add(1, Ordering::Relaxed);
            false
        }),
    )
    .unwrap();
    let first = Material {
        facts: [42].into(),
        ..Material::default()
    };
    let (h, j, _) = evidence_rows(&conn, &first, &mut restores).unwrap();
    assert_eq!((h.len(), j.len()), (1, 1));
    assert!(
        steps.load(Ordering::Relaxed) > 100,
        "the first lookup reads the journal"
    );
    // The restore link can appear only in the journal's receipt.
    conn.execute(
        "INSERT INTO memory_journal(project_path,decision_key,operation,receipt_json,applied_at)
        VALUES (?1,'late','restore','{\"restoredDecisionKey\":\"second\"}',1)",
        [PROJECT],
    )
    .unwrap();
    steps.store(0, Ordering::Relaxed);
    let second = Material {
        facts: [43].into(),
        ..Material::default()
    };
    let (h, j, _) = evidence_rows(&conn, &second, &mut restores).unwrap();
    assert_eq!((h.len(), j.len()), (1, 2));
    assert!(
        steps.load(Ordering::Relaxed) < 10,
        "the second lookup does not read old journal rows"
    );
    conn.progress_handler(0, None::<fn() -> bool>).unwrap();
}

#[test]
fn a_delete_round_follows_restore_links_kept_in_each_evidence_field() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    let facts = Material {
        facts: [42].into(),
        ..Material::default()
    };
    receipt(&conn, "original", Some(42));
    history(&conn, "original", &json!([{"text":"original quote"}]), 1);
    let mut restores = RestoreEdges::default();
    let (_, journal, _) = evidence_rows(&conn, &facts, &mut restores).unwrap();
    assert_eq!(journal.len(), 1);

    let edge = |key| json!({"nested": [{"restoredDecisionKey":key}]}).to_string();
    conn.execute("INSERT INTO memory_history(memory_id,revision,previous_text,applied_at,reason,evidence_json,source_ids_json,decision_key)
        VALUES (501,2,'',2,'restore',?1,'[]','history-only')", [edge("original")]).unwrap();
    conn.execute("INSERT INTO memory_journal(project_path,decision_key,operation,receipt_json,applied_at,before_json,after_json)
        VALUES (?1,'before-only','restore','{}',2,?2,NULL), (?1,'after-only','restore','{}',2,NULL,?3),
               (?1,'receipt-only','restore',?4,2,NULL,NULL)", params![
        PROJECT, edge("history-only"), edge("before-only"), edge("after-only"),
    ]).unwrap();
    let (history, journal, memories) = evidence_rows(&conn, &facts, &mut restores).unwrap();
    assert_eq!(
        history.len(),
        2,
        "the history edge was appended during the round"
    );
    assert_eq!(journal.len(), 4, "each journal field extends the chain");
    assert_eq!(memories, [501].into());
}

/// A restore of a revision copies its quotes into a wrapper under a new
/// decision key that names no fact; a restore of that nests the wrapper,
/// and an undo records the key it undid. The quotes go from every one of
/// them; another chat's stay.
#[test]
fn quotes_copied_by_restores_and_restores_of_restores_go_with_the_chat() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    receipt(&conn, "k0", Some(42));
    history(
        &conn,
        "k0",
        &json!([{"text": "QUOTE-0", "window": "WINDOW-0", "start": 1}]),
        1,
    );
    receipt(&conn, "k1", None);
    history(
        &conn,
        "k1",
        &json!({"restoredDecisionKey": "k0", "originalEvidence": [{"text": "QUOTE-1", "window": "WINDOW-1"}]}),
        2,
    );
    receipt(&conn, "k2", None);
    history(
        &conn,
        "k2",
        &json!({"restoredDecisionKey": "k1", "originalEvidence":
            {"restoredDecisionKey": "k0", "originalEvidence": [{"text": "QUOTE-2", "window": "WINDOW-2"}]}}),
        3,
    );
    receipt(&conn, "undo:k2", None);
    history(
        &conn,
        "undo:k2",
        &json!({"restoredDecisionKey": "k2", "revision": 3}),
        4,
    );
    receipt(&conn, "k3", None);
    history(
        &conn,
        "k3",
        &json!({"restoredDecisionKey": "undo:k2", "originalEvidence":
            {"restoredDecisionKey": "k0", "originalEvidence": [{"text": "QUOTE-3", "window": "WINDOW-3"}]}}),
        5,
    );
    // Another chat's revision, and a restore of it.
    receipt(&conn, "k9", Some(99));
    history(
        &conn,
        "k9",
        &json!([{"text": "OTHER-9", "window": "OTHER-W"}]),
        6,
    );
    receipt(&conn, "k10", None);
    history(
        &conn,
        "k10",
        &json!({"restoredDecisionKey": "k9", "originalEvidence": [{"text": "OTHER-10"}]}),
        7,
    );
    let material = Material {
        facts: [42].into(),
        ..Material::default()
    };
    let (history_rows, journal_rows, _) =
        evidence_rows(&conn, &material, &mut RestoreEdges::default()).unwrap();
    assert_eq!(history_rows.len(), 5);
    assert_eq!(journal_rows.len(), 5);
    for rowid in history_rows {
        scrub_history(&conn, rowid).unwrap();
    }
    for rowid in journal_rows {
        scrub_journal(&conn, rowid).unwrap();
    }
    let text: String = conn
        .query_row(
            "SELECT group_concat(evidence_json, '|') || (SELECT group_concat(before_json || after_json, '|') FROM memory_journal)
               FROM memory_history",
            [],
            |row| row.get(0),
        )
        .unwrap();
    for gone in ["QUOTE-", "WINDOW-"] {
        assert!(!text.contains(gone), "{gone} is left: {text}");
    }
    for kept in ["OTHER-9", "OTHER-W", "OTHER-10", "restoredDecisionKey"] {
        assert!(text.contains(kept), "{kept} went: {text}");
    }
}

/// A start with no delete unfinished turns the search index's secure-delete
/// option off when a delete cut off at the wrong moment left it on.
#[test]
fn a_start_resets_the_search_index_secure_delete_option() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    conn.execute(
        "INSERT INTO message_history_fts(message_history_fts, rank) VALUES ('secure-delete', 1)",
        [],
    )
    .unwrap();
    crate::context_migrations::retire_114::settle(&mut conn).unwrap();
    let on: i64 = conn
        .query_row(
            "SELECT CAST(v AS INTEGER) FROM message_history_fts_config WHERE k = 'secure-delete'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(on, 0);
}

/// The record of who started a chat is never written for a closed chat id,
/// even by a Setup's write queued before the chat was closed.
#[test]
fn no_record_of_who_started_a_closed_chat_is_written() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    assert!(rows::begin_delete(&conn, "ses_closed", "agent-1", 1).unwrap());
    let row = |session: &str| rows::Row {
        session: cortexkit_role_compaction::read::SessionRef::new("thalamus", "pi", session),
        agent_id: "agent-1".into(),
        role: rows::Role::Head,
    };
    assert!(!rows::insert(&conn, &row("ses_closed"), 1).unwrap());
    assert!(rows::insert(&conn, &row("ses_open"), 1).unwrap());
    assert!(rows::stamps(&conn, "ses_closed").unwrap().is_empty());
}

/// At start the marker watch first reports the marker as it stands. The
/// start round waits for that report and reads the list once; the report
/// makes no second round.
#[tokio::test(start_paused = true)]
async fn the_marker_watchs_first_report_folds_into_the_start_round() {
    let dir = tempfile::tempdir().unwrap();
    let host = std::sync::Arc::new(super::support_tests::TestHost::new(
        store(dir.path()),
        dir.path(),
    ));
    let listed = std::sync::Arc::new(super::support_tests::Listed::default());
    let retire = crate::retire::Retire::new(std::sync::Arc::clone(&listed), host);
    // The list and writer in this fixture answer in the caller's poll. The
    // run can suspend on a marker/wake, but not on external work or budget.
    let running = tokio::task::unconstrained(std::sync::Arc::clone(&retire).run());
    tokio::pin!(running);
    assert!(futures_util::poll!(&mut running).is_pending());
    assert_eq!(listed.reads(), 0, "the start round waits for the watch");
    retire.marker_changed();
    assert!(futures_util::poll!(&mut running).is_pending());
    assert_eq!(listed.reads(), 1);
    // With no work pending, a later change makes exactly one more read.
    retire.marker_changed();
    assert!(futures_util::poll!(&mut running).is_pending());
    assert_eq!(listed.reads(), 2);
}
