//! Quotes of a deleted chat in the history of kept memories, and what a
//! retire leaves of the memories around them.

use std::path::Path;
use std::sync::{Arc, LazyLock};

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::{params, Connection};

use super::fixture_tests::{seed_session, store, AGENT, GONE, HARNESS, OTHER, PROJECT};
use super::support_tests::{delete_recorded, keep_state, nothing_listed, TestHost};
use crate::retire::rows::{self, Role, Row};
use crate::retire::Retire;

/// A fact of `session`'s publication, as seeded.
fn fact_of(conn: &Connection, session: &str) -> i64 {
    conn.query_row(
        "SELECT id FROM memory_pending_facts WHERE publication_id = ?1 LIMIT 1",
        [format!("pub-{session}")],
        |row| row.get(0),
    )
    .unwrap()
}

/// A decision on `fact` that revised memory 501 and kept `quote` as its
/// evidence, as the summarizer's second turn records one: a receipt naming
/// the fact, a history row and a journal row.
fn revised(conn: &Connection, key: &str, fact: i64, quote: &str, revision: i64) {
    conn.execute(
        "INSERT OR IGNORE INTO memories (id, level, owner_id, category, origin_category, content,
             normalized_hash, revision, first_seen_at, created_at, updated_at, last_seen_at, status)
         VALUES (501, 'project', ?1, 'swe:naming', 'NAMING', 'After.', 'h501', 2, 1, 1, 1, 1, 'active')",
        [PROJECT],
    )
    .unwrap();
    let evidence = serde_json::json!([{
        "blockStartOrdinal": 1, "partIndex": 0, "start": 0, "end": quote.len(),
        "text": quote, "window": format!("the message around {quote}"),
    }]);
    conn.execute(
        "INSERT INTO memory_decision_receipts (decision_key, project_path, fact_id, receipt_json, resolved_at)
         VALUES (?1, ?2, ?3, '{}', 1)",
        params![key, PROJECT, fact],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_history (memory_id, revision, previous_text, after_text, before_json, after_json,
                                     applied_at, reason, evidence_json, source_ids_json, decision_key)
         VALUES (501, ?3, 'Before.', 'After.', '{}', '{}', 1, 'edit', ?2, '[501]', ?1)",
        params![key, evidence.to_string(), revision],
    )
    .unwrap();
    let decision = serde_json::json!({"version": 1, "decisionKey": key, "evidence": evidence});
    conn.execute(
        "INSERT INTO memory_journal (project_path, decision_key, operation, receipt_json, applied_at,
                                     before_json, after_json)
         VALUES (?1, ?2, 'edit', '{}', 1, ?3, ?3)",
        params![PROJECT, key, decision.to_string()],
    )
    .unwrap();
}

fn holding(conn: &Connection, quote: &str) -> (i64, i64) {
    conn.query_row(
        "SELECT (SELECT count(*) FROM memory_history WHERE instr(evidence_json, ?1) > 0),
                (SELECT count(*) FROM memory_journal
                  WHERE instr(before_json, ?1) > 0 OR instr(after_json, ?1) > 0)",
        [quote],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

/// The deleted chat's quotes go from the history and journal of a kept
/// memory, with the text around them; another chat's quote in the same
/// memory's history stays, and so does every record's place in the chat.
#[tokio::test]
async fn a_deleted_chats_quotes_go_and_another_chats_stay() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    assert!(seed_session(&conn, GONE, HARNESS, 1).is_empty());
    assert!(seed_session(&conn, OTHER, HARNESS, 1).is_empty());
    revised(&conn, "dec-gone", fact_of(&conn, GONE), "zqgonequotezq", 1);
    revised(
        &conn,
        "dec-other",
        fact_of(&conn, OTHER),
        "zqotherquotezq",
        2,
    );
    rows::insert(
        &conn,
        &Row {
            session: SessionRef::new("thalamus", HARNESS, GONE),
            agent_id: AGENT.into(),
            role: Role::Head,
        },
        1,
    )
    .unwrap();
    let host = Arc::new(TestHost::new(conn, dir.path()));
    keep_state(&host.store, &SessionRef::new("thalamus", HARNESS, GONE));
    let retire = Retire::new(nothing_listed(), Arc::clone(&host));
    delete_recorded(&retire, AGENT).await;
    let conn = host.conn.lock().unwrap();
    assert_eq!(holding(&conn, "zqgonequotezq"), (0, 0));
    assert_eq!(holding(&conn, "zqotherquotezq"), (1, 1));
    let kept: String = conn
        .query_row(
            "SELECT evidence_json FROM memory_history WHERE decision_key = 'dec-gone'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let kept: serde_json::Value = serde_json::from_str(&kept).unwrap();
    assert_eq!(
        kept,
        serde_json::json!([{"blockStartOrdinal": 1, "partIndex": 0, "start": 0, "end": 13}])
    );
    let after_text: String = conn
        .query_row(
            "SELECT after_text FROM memory_history WHERE decision_key = 'dec-gone'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(after_text, "After.");
}

/// The nightly reflection writes notes about the person drawn from events
/// of several chats, under its own run's chat id and with no link to those
/// chats. A retire leaves them untouched.
#[tokio::test]
async fn a_retire_leaves_the_nightly_reflections_notes_about_the_person() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    assert!(seed_session(&conn, GONE, HARNESS, 1).is_empty());
    rows::insert(
        &conn,
        &Row {
            session: SessionRef::new("thalamus", HARNESS, GONE),
            agent_id: AGENT.into(),
            role: Role::Head,
        },
        1,
    )
    .unwrap();
    // As `reflect_events` writes one: its session is the run's child.
    conn.execute(
        "INSERT INTO memory_observations (content, proposed_category, session_id, project_id,
             source_start_ordinal, source_end_ordinal, created_at)
         VALUES ('Prefers short answers in the morning', 'mc:user-unsorted', 'dreamer-child-7', ?1,
                 NULL, NULL, 5)",
        [PROJECT],
    )
    .unwrap();
    let notes = |conn: &Connection| -> Vec<(i64, String, Option<i64>)> {
        conn.prepare(
            "SELECT id, content, consumed_at FROM memory_observations
              WHERE session_id = 'dreamer-child-7' ORDER BY id",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    };
    let before = notes(&conn);
    assert_eq!(before.len(), 1);
    let host = Arc::new(TestHost::new(conn, dir.path()));
    let retire = Retire::new(nothing_listed(), Arc::clone(&host));
    delete_recorded(&retire, AGENT).await;
    let conn = host.conn.lock().unwrap();
    assert_eq!(
        rows::decided(&conn, GONE)
            .unwrap()
            .map(|(state, _)| state)
            .as_deref(),
        Some("deleted")
    );
    assert_eq!(notes(&conn), before);
}

fn clause_evidence_writes<'a>(
    name: &'a str,
    text: &'a str,
) -> impl Iterator<Item = (bool, &'a str)> {
    use regex::Regex;

    static INSERT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?is)INSERT\s+(?:OR\s+\w+\s+)?INTO\s+(?:\w+\s*\.\s*)?memory_clause_evidence\b")
            .unwrap()
    });
    static FROM_CLAUSE_ROWS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)\b(FROM|JOIN)\s+memory_clause_evidence\b").unwrap());
    // The import reads an attached snapshot. It remaps only the memory ID;
    // the evidence columns must come straight from the matching source row.
    static IMPORT_COPY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?ix)\A INSERT\s+INTO\s+memory_clause_evidence\s*
                \(\s*memory_id,\s*revision,\s*clause_ordinal,\s*text_hash,\s*evidence_json\s*\)\s+
                SELECT\s+\?1,\s*revision,\s*clause_ordinal,\s*text_hash,\s*evidence_json\s+
                FROM\s+import_source\.memory_clause_evidence\b",
        )
        .unwrap()
    });

    INSERT.find_iter(text).map(move |hit| {
        // The statement runs to the end of its string literal.
        let statement = &text[hit.start()..];
        let statement = &statement[..statement.find('"').unwrap_or(statement.len())];
        let copied = FROM_CLAUSE_ROWS.is_match(statement)
            || (name == "import/project.rs" && IMPORT_COPY.is_match(statement))
            // The summarizer's revision writes the evidence it read from
            // the revised memories' own clause rows.
            || (name == "summary/two_pass/applier.rs"
                && text.contains(
                    "SELECT text_hash, evidence_json FROM memory_clause_evidence WHERE memory_id = ?1 AND revision = ?2",
                )
                && statement.contains("VALUES (?1, ?2, ?3, ?4, ?5)"));
        (copied, statement)
    })
}

#[test]
fn a_schema_qualified_insert_of_new_clause_evidence_is_not_a_copy() {
    let statement = "INSERT INTO main.memory_clause_evidence
        (memory_id, revision, clause_ordinal, text_hash, evidence_json)
        VALUES (?1, ?2, ?3, ?4, (SELECT ?5 FROM import_source.memory_clause_evidence LIMIT 1))";
    assert_eq!(
        clause_evidence_writes("import/project.rs", statement).collect::<Vec<_>>(),
        [(false, statement)]
    );
}

/// No writer of the module creates a `memory_clause_evidence` row except by
/// copying clause rows that already exist: so a store holds none made from
/// a chat's text, and a retire has none to remove. A writer that creates
/// clause evidence from a decision or from chat text must come with a step
/// in the retire's scrub (`retire/scrub.rs`) that removes a deleted chat's
/// quotes from it.
#[test]
fn no_writer_creates_clause_evidence_except_by_copying_it() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    crate::embedded_text_tests::rust_sources(&root, &mut files);
    let mut found = Vec::new();
    let mut copies = 0;
    for file in files {
        let text = crate::embedded_text_tests::source_text(&file);
        let name = crate::embedded_text_tests::relative_name(&root, &file);
        for (copied, statement) in clause_evidence_writes(&name, &text) {
            if copied {
                copies += 1;
            } else {
                found.push(format!(
                    "{name}: {}",
                    statement.split_whitespace().collect::<Vec<_>>().join(" ")
                ));
            }
        }
    }
    assert!(
        found.is_empty(),
        "a writer creates clause evidence other than by copying it: {found:?}. Clause evidence made from a decision or from chat text needs a step in the retire scrub (retire/scrub.rs) that removes a deleted chat's quotes from it"
    );
    // The scan sees today's copying writers, so it would see a new one.
    assert!(copies >= 7, "{copies}");
}
