//! The write gate discards a nightly run's whole result when a retire
//! started deleting a chat after the run started: what the run showed a
//! model may come from that chat. The second review's probe wrote an update
//! of an existing memory from an observation deleted since planning; at the
//! gate, every kind of write a run makes is discarded alike.

use super::*;

/// One write of a nightly run: an update of an existing memory, as the
/// user-memory review makes from the observations it showed a model.
fn update(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    tx.execute(
        "UPDATE memories SET content = 'Text derived from the retired chat' WHERE id = 1",
        [],
    )
    .map(|_| ())
    .map_err(|error| error.to_string())
}

fn content(db: &ContextDb) -> String {
    db.with_connection(|conn| {
        conn.query_row("SELECT content FROM memories WHERE id = 1", [], |row| {
            row.get(0)
        })
    })
    .unwrap()
}

#[test]
fn a_run_whose_chat_was_deleted_since_it_started_has_its_whole_result_discarded() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO memories (id, level, owner_id, category, origin_category, content,
                 normalized_hash, first_seen_at, created_at, updated_at, last_seen_at, source_type)
             VALUES (1, 'project', 'pj-retire', 'swe:naming', 'NAMING', 'Prefers concise answers',
                     'h', 1, 1, 1, 1, 'dreamer')",
            [],
        )
    })
    .unwrap();
    let engine = Engine::new("this", Vec::new());
    let owner = OwnerKey::project("pj-retire");
    let window = || Ok(());
    let gate = |run_id| Gate {
        owner: &owner,
        carrier: "pj-retire",
        locks: &[],
        run_id,
        gens: &[],
        window: &window,
    };
    // Run 1 starts, then a retire starts deleting a chat, then run 1 writes.
    db.with_connection(|conn| crate::retire::fence::mark_run(conn, 1))
        .unwrap();
    db.with_connection(|conn| crate::retire::rows::begin_delete(conn, "ses_retired", "agent-1", 5))
        .unwrap();
    match engine.commit(&db, &gate(1), update) {
        Gated::Refused(reason) => assert!(reason.contains("being deleted by a retire"), "{reason}"),
        _ => panic!("the run's write was not discarded"),
    }
    assert_eq!(content(&db), "Prefers concise answers");
    // A run that started after the delete finished writes. (One that starts
    // while the chat is still being deleted could read its rows, and is
    // discarded too.)
    db.with_connection(|conn| crate::retire::rows::finish_delete(conn, "ses_retired", 6))
        .unwrap();
    db.with_connection(|conn| crate::retire::fence::mark_run(conn, 2))
        .unwrap();
    assert!(matches!(
        engine.commit(&db, &gate(2), update),
        Gated::Written(())
    ));
    assert_eq!(content(&db), "Text derived from the retired chat");
}
