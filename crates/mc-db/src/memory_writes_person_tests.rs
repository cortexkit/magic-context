use super::*;

fn memory_ids(conn: &Connection) -> Vec<i64> {
    conn.prepare("SELECT id FROM memories ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn purge_approved_rejects_the_entire_batch_if_an_id_is_outside_the_project() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    for (id, level, owner) in [
        (1, "project", "pj-approved"),
        (2, "project", "pj-other"),
        (3, "workspace", "pj-approved"),
    ] {
        conn.execute(
            "INSERT INTO memories(id, level, owner_id, category, origin_category, content,
                                  normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
             VALUES (?1, ?2, ?3, 'test:category', 'test:category', 'text', ?4, 1, 1, 1, 1)",
            params![id, level, owner, format!("hash-{id}")],
        ).unwrap();
    }

    for (outside, reason) in [(2, "wrong project"), (3, "wrong level")] {
        let tx = conn.transaction().unwrap();
        let result = purge_approved(
            &tx,
            ReviewedDelete::from_approved_review("pj-approved", &[1, outside]),
        );
        assert!(
            matches!(result, Err(rusqlite::Error::QueryReturnedNoRows)),
            "accepted {reason}: {result:?}"
        );
        // Check before rollback could conceal a delete of the valid first ID.
        assert_eq!(memory_ids(&tx), [1, 2, 3], "partial purge for {reason}");
        let receipts: i64 = tx
            .query_row(
                "SELECT count(*) FROM memory_journal WHERE operation = 'person_delete'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(receipts, 0, "recorded a purge for {reason}");
        tx.commit().unwrap();
    }

    let tx = conn.transaction().unwrap();
    purge_approved(
        &tx,
        ReviewedDelete::from_approved_review("pj-approved", &[1]),
    )
    .unwrap();
    tx.commit().unwrap();
    assert_eq!(memory_ids(&conn), [2, 3]);
}
