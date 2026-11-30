//! Deleting one session's rows from `context.db`.

use std::collections::BTreeMap;

use rusqlite::Connection;

use super::fixture_tests::{dump, seed_session, session_tables, store, GONE, HARNESS, OTHER};
use crate::retire::delete::{delete_session, interrupt};
use crate::retire::tables::{Scope, DELETED};

/// Seed the session to retire and another one, three rows each.
fn seeded(dir: &std::path::Path) -> Connection {
    let conn = store(dir);
    let refused = seed_session(&conn, GONE, HARNESS, 3);
    let refused_other = seed_session(&conn, OTHER, HARNESS, 3);
    assert!(refused.is_empty(), "{refused:#?}");
    assert!(refused_other.is_empty(), "{refused_other:#?}");
    conn
}

fn mentions(row: &str, session: &str) -> bool {
    row.contains(session)
}

/// Rows that are not the retired session's, by table.
fn others(all: &BTreeMap<String, Vec<String>>) -> BTreeMap<String, Vec<String>> {
    all.iter()
        .map(|(table, rows)| {
            (
                table.clone(),
                rows.iter().filter(|row| !mentions(row, GONE)).cloned().collect(),
            )
        })
        .collect()
}

/// Tables whose rows the comparison by text can't attribute: the replica's
/// outbox for deleted observations, the classification items whose excerpt
/// is cleared, and the links between facts and blocks, which name neither
/// session (each is counted above instead).
const WRITTEN_BY_THE_DELETE: &[&str] = &[
    "replica_outbox",
    "replica_ids",
    "memory_classification_items",
    "memory_fact_block_links",
];

#[test]
fn a_retire_deletes_the_sessions_rows_and_keeps_project_property_and_other_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = seeded(dir.path());
    let before = dump(&conn);
    let removed = delete_session(&mut conn, HARNESS, GONE).unwrap();
    let after = dump(&conn);
    assert!(removed.rows > 0);
    assert_eq!(removed.shared_skipped, 0);

    // No session-keyed row of the retired session is left, except the
    // smart note, which belongs to the project.
    for (table, _) in session_tables(&conn) {
        let left: i64 = conn
            .query_row(
                &format!("SELECT count(*) FROM \"{table}\" WHERE session_id = ?1"),
                [GONE],
                |row| row.get(0),
            )
            .unwrap();
        let expected = i64::from(table == "notes");
        assert_eq!(left, expected, "{table} keeps {left} rows of the retired session");
    }
    let smart: String = conn
        .query_row("SELECT type FROM notes WHERE session_id = ?1", [GONE], |row| row.get(0))
        .unwrap();
    assert_eq!(smart, "smart");
    for table in [
        "memory_publications",
        "memory_tool_proposals",
        "memory_fact_blocks",
    ] {
        let left: i64 = conn
            .query_row(
                &format!("SELECT count(*) FROM {table} WHERE source_session_id = ?1"),
                [GONE],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(left, 0, "{table}");
    }
    for (table, expected) in [
        ("memory_pending_facts", 4),
        ("memory_fact_block_links", 4),
        ("memory_activity_ledger", 1),
    ] {
        // Only the other session's chain is left.
        assert_eq!(after[table].len(), expected, "{table}: {:?}", after[table]);
    }
    // The memory written in the session, the promoted primer, the receipt
    // and the plugin's move journal stay byte for byte.
    for table in ["memories", "primers", "memory_decision_receipts", "migration_pending"] {
        assert_eq!(after[table], before[table], "{table}");
    }
    // The classification row stays, without its chat excerpt.
    let excerpts: Vec<(String, Option<String>)> = conn
        .prepare("SELECT source_session_id, excerpt FROM memory_classification_items ORDER BY 1")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        excerpts,
        [
            (OTHER.to_owned(), Some(format!("excerpt of {OTHER}"))),
            (GONE.to_owned(), None)
        ]
    );
    // Every row of the other session, and every row that names neither,
    // is untouched.
    let (mut kept_before, mut kept_after) = (others(&before), others(&after));
    for table in WRITTEN_BY_THE_DELETE {
        kept_before.remove(*table);
        kept_after.remove(*table);
    }
    assert_eq!(kept_after, kept_before);
    eprintln!(
        "deleted {} rows in {} transactions, longest {:?}",
        removed.rows, removed.transactions, removed.longest
    );
}

#[test]
fn every_deleted_tables_rows_were_seeded_so_the_test_above_proves_them() {
    let dir = tempfile::tempdir().unwrap();
    let conn = seeded(dir.path());
    let mut empty = Vec::new();
    for table in DELETED {
        let sql = match table.scope {
            Scope::Harness(_) | Scope::Session | Scope::MessageText => {
                format!("SELECT count(*) FROM \"{}\" WHERE session_id = ?1", table.name)
            }
            Scope::Publication | Scope::SourceSession => format!(
                "SELECT count(*) FROM \"{}\" WHERE source_session_id = ?1",
                table.name
            ),
            Scope::OfPublication => format!(
                "SELECT count(*) FROM \"{}\" WHERE publication_id = 'pub-' || ?1",
                table.name
            ),
            Scope::FactLink => "SELECT count(*) FROM memory_fact_block_links l
                 JOIN memory_pending_facts f ON f.id = l.fact_id WHERE f.publication_id = 'pub-' || ?1"
                .into(),
        };
        let count: i64 = conn.query_row(&sql, [GONE], |row| row.get(0)).unwrap();
        if count == 0 {
            empty.push(table.name);
        }
    }
    assert!(empty.is_empty(), "tables with no seeded row of the session: {empty:?}");
}

#[test]
fn a_session_id_shared_with_another_harness_keeps_the_rows_it_cannot_tell_apart() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    seed_session(&conn, GONE, HARNESS, 2);
    seed_session(&conn, GONE, "opencode", 2);
    let before = dump(&conn);
    let removed = delete_session(&mut conn, HARNESS, GONE).unwrap();
    assert!(removed.shared_skipped > 0);
    let after = dump(&conn);
    for table in DELETED {
        let rows_before = before.get(table.name).cloned().unwrap_or_default();
        let rows_after = after.get(table.name).cloned().unwrap_or_default();
        match table.scope {
            // Rows keyed by harness: only this harness's go.
            Scope::Harness(_) => {
                let opencode: Vec<&String> =
                    rows_before.iter().filter(|row| row.contains("'opencode'")).collect();
                let left: Vec<&String> = rows_after.iter().collect();
                assert!(
                    opencode.iter().all(|row| left.contains(row)),
                    "{} lost a row of the other harness",
                    table.name
                );
                assert!(
                    !rows_after.iter().any(|row| {
                        row.contains(&format!("'{HARNESS}'"))
                            && mentions(row, GONE)
                            && !row.contains("'smart'")
                    }),
                    "{} keeps a row of the retired harness",
                    table.name
                );
            }
            // Everything else names the session id alone and stays, apart
            // from the counters the deleted rows' triggers bump.
            _ if !matches!(
                table.name,
                "memory_stage_attempts" | "compartment_history_versions" | "session_meta"
            ) =>
            {
                assert_eq!(rows_after, rows_before, "{}", table.name)
            }
            _ => {}
        }
    }
}

/// A delete cut off after any of its write transactions, then run again,
/// ends in exactly the state one uninterrupted run leaves.
#[test]
fn an_interrupted_delete_resumes_to_the_same_end_state() {
    let template = tempfile::tempdir().unwrap();
    let seeded_path = template.path().join("context.db");
    let total = {
        let mut conn = seeded(template.path());
        // Measure on a copy, keep the template untouched.
        drop(conn);
        let copy = tempfile::tempdir().unwrap();
        std::fs::copy(&seeded_path, copy.path().join("context.db")).unwrap();
        conn = Connection::open(copy.path().join("context.db")).unwrap();
        let removed = delete_session(&mut conn, HARNESS, GONE).unwrap();
        (removed.transactions, dump(&conn))
    };
    let (transactions, expected) = total;
    assert!(transactions > 5, "{transactions}");
    for cut in 1..transactions {
        let copy = tempfile::tempdir().unwrap();
        std::fs::copy(&seeded_path, copy.path().join("context.db")).unwrap();
        let mut conn = Connection::open(copy.path().join("context.db")).unwrap();
        interrupt::after(cut);
        let error = delete_session(&mut conn, HARNESS, GONE).unwrap_err();
        assert_eq!(error, "interrupted", "cut after {cut}");
        drop(conn);
        let mut conn = Connection::open(copy.path().join("context.db")).unwrap();
        delete_session(&mut conn, HARNESS, GONE).unwrap();
        let mut after = dump(&conn);
        let mut expected = expected.clone();
        // The outbox records when each change was captured; compare what.
        for map in [&mut after, &mut expected] {
            if let Some(rows) = map.get_mut("replica_outbox") {
                *rows = rows.iter().map(|row| row.split(',').take(4).collect::<Vec<_>>().join(",")).collect();
                rows.sort();
            }
            if let Some(rows) = map.get_mut("replica_ids") {
                *rows = rows.iter().map(|row| row.split(',').take(3).collect::<Vec<_>>().join(",")).collect();
                rows.sort();
            }
        }
        assert_eq!(after, expected, "cut after {cut} of {transactions}");
    }
}

#[test]
fn an_empty_session_id_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    assert!(delete_session(&mut conn, HARNESS, "").is_err());
    assert!(delete_session(&mut conn, "", GONE).is_err());
}
