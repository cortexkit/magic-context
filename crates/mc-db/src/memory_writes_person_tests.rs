use super::*;

#[test]
fn the_persons_revision_advances_the_high_part_without_spilling_the_low_part() {
    assert_eq!(next_person(0), 0x1_0001);
    assert_eq!(next_person(7), 0x1_0008);
    assert_eq!(next_person(0x1_FFFE), 0x2_FFFF);
    assert_eq!(next_person(0x1_FFFF), 0x2_FFFF);
}

#[test]
fn undoing_a_nightly_level_change_reserves_the_persons_revision() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    conn.execute_batch(
        "INSERT INTO memories(id, level, owner_id, category, origin_category, content,
                              normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
         VALUES (1, 'project', 'pj-home', 'swe:architecture', 'ARCHITECTURE', 'text', 'hash', 1, 1, 1, 1);",
    ).unwrap();
    let before = history_snapshot(&conn, 1).unwrap().unwrap();
    conn.execute_batch(
        "UPDATE memories SET level = 'workspace', owner_id = 'ws-other', revision = 7;",
    )
    .unwrap();
    crate::replica_writer::test_support::mark_sent(&conn);
    let owner = OwnerRef {
        level: "project".into(),
        owner_id: "pj-home".into(),
    };
    let plan = RunUndo {
        restore: vec![(Target { id: 1, revision: 7 }, Some(before))],
        ..RunUndo::default()
    };
    undo_run(&mut conn, &owner, 1, &plan).unwrap();
    let restored = get_memory(&conn, 1).unwrap().unwrap();
    assert_eq!(
        (restored.level, restored.owner_id, restored.revision),
        (owner.level, owner.owner_id, 65_544)
    );
    let revisions = conn.query_row(
        "SELECT base_revision, revision FROM replica_outbox WHERE kind = 'memory' AND local_id = 1 AND state = 'pending'",
        [],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
    ).unwrap();
    assert_eq!(revisions, (7, 65_544));
}

/// Undoing a text edit gives the old text its share and verification marks
/// back. Undoing an edit of another field keeps a check that ran since.
#[test]
fn an_undo_restores_the_checks_of_a_text_only_with_that_text() {
    let owner = OwnerRef {
        level: "project".into(),
        owner_id: "pj-home".into(),
    };
    let checks = |conn: &Connection| {
        let row = history_snapshot(conn, 1).unwrap().unwrap();
        (
            row["shareable"].as_i64().unwrap(),
            row["verificationStatus"].as_str().unwrap().to_owned(),
            row["verifiedAt"].as_i64(),
        )
    };
    let edits = [
        Edit {
            content: Some("The release needs two green runs.".into()),
            ..Edit::default()
        },
        Edit {
            importance: Some(90),
            ..Edit::default()
        },
    ];
    let checked_at = |at| (1, "verified".to_owned(), Some(at));
    for (edit, after_edit, after_undo) in [
        (&edits[0], (0, "unverified".to_owned(), None), checked_at(5)),
        (&edits[1], checked_at(5), checked_at(9)),
    ] {
        let mut conn = crate::context_db::ContextDb::fresh_in_memory();
        let text = "The release needs one green run.";
        conn.execute(
            "INSERT INTO memories(id, level, owner_id, category, origin_category, content,
                normalized_hash, first_seen_at, created_at, updated_at, last_seen_at, importance,
                shareable, verification_status, verified_at)
             VALUES (1, 'project', 'pj-home', 'swe:architecture', 'ARCHITECTURE', ?1, ?2,
                1, 1, 1, 1, 40, 1, 'verified', 5)",
            params![text, normalized_hash(text)],
        )
        .unwrap();
        let target = |conn: &Connection| Target {
            id: 1,
            revision: get_memory(conn, 1).unwrap().unwrap().revision,
        };
        let first = target(&conn);
        super::edit(&mut conn, &owner, first, edit).unwrap();
        assert_eq!(checks(&conn), after_edit);
        let edited = target(&conn);
        let entry = entry(&conn, 1, edited.revision).unwrap().unwrap();
        if after_edit.2.is_some() {
            conn.execute_batch("UPDATE memories SET verified_at = 9 WHERE id = 1")
                .unwrap();
        }
        undo(&mut conn, &owner, edited, &entry).unwrap();
        let restored = history_snapshot(&conn, 1).unwrap().unwrap();
        assert_eq!(restored["content"], text);
        assert_eq!(restored["importance"], 40);
        assert_eq!(checks(&conn), after_undo);
    }
}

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
