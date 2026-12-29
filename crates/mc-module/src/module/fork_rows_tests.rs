use super::*;

fn summary(conn: &Connection, sequence: i64, through: i64) {
    conn.execute(
        "INSERT INTO compartments (session_id, harness, sequence, start_message, end_message, start_message_id, end_message_id, title, content, p1, created_at)
         VALUES ('origin', 'host', ?1, ?2, ?2, ?3, ?3, 'title', 'summary text', 'summary text', 1)",
        params![sequence, through, format!("origin-{through}")],
    ).unwrap();
}

fn keys() -> (SessionRef, SessionRef) {
    (
        SessionRef::new("runner", "host", "origin"),
        SessionRef::new("runner", "host", "fork"),
    )
}

fn shared(through: u64) -> BTreeMap<u64, (String, String)> {
    (1..=through)
        .map(|ordinal| {
            (
                ordinal,
                (format!("origin-{ordinal}"), format!("fork-{ordinal}")),
            )
        })
        .collect()
}

#[test]
fn fork_rows_recover_between_stores_and_copy_only_the_shared_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    let (origin, fork) = keys();
    db.with_connection(|conn| {
        summary(conn, 1, 2);
        summary(conn, 2, 4);
    });
    let copy = || {
        db.with_connection(|conn| Rows::read(conn, &origin, &fork, 2, &shared(2)))
            .unwrap()
            .write(&db, &fork)
            .unwrap()
    };

    copy();
    assert!(store.read_state(&fork).unwrap().is_none());
    assert_eq!(db.compartments("host", "fork").unwrap().len(), 1);
    // A restart finds these committed rows but not a fork session to restore.
    clean(&db, &fork, false).unwrap();
    assert!(db.compartments("host", "fork").unwrap().is_empty());
    copy();
    store
        .save(&fork, &crate::store::Durable::default())
        .unwrap();
    clean(&db, &fork, true).unwrap();
    let rows = db.compartments("host", "fork").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].end_message_id, "fork-2");
    db.with_connection(|conn| {
        conn.execute("DELETE FROM compartments WHERE session_id='origin'", [])
            .unwrap();
    });
    assert_eq!(db.compartments("host", "fork").unwrap().len(), 1);
}

#[test]
fn a_summary_with_an_empty_or_older_id_is_copied_by_its_position() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let (origin, fork) = keys();
    db.with_connection(|conn| {
        summary(conn, 1, 2);
        summary(conn, 2, 3);
        conn.execute(
            "UPDATE compartments SET start_message_id = '', end_message_id = 'before-the-move' WHERE sequence = 1",
            [],
        )
        .unwrap();
    });
    db.with_connection(|conn| Rows::read(conn, &origin, &fork, 3, &shared(3)))
        .unwrap()
        .write(&db, &fork)
        .unwrap();
    let rows = db.compartments("host", "fork").unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].end_message_id, "fork-2");
    assert_eq!(rows[1].end_message_id, "fork-3");
}

#[test]
fn fork_rows_do_not_copy_a_fact_in_flight_or_its_publication() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let (origin, fork) = keys();
    db.with_connection(|conn| {
        summary(conn, 1, 2);
        conn.execute(
            "INSERT INTO memory_publications(publication_id, project_path, source_session_id) VALUES ('first-turn', '/project', 'origin')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO memory_pending_facts(project_path, publication_id, fact_index, category, content, compartment_id)
             VALUES ('/project', 'first-turn', 0, 'Decisions', 'to verify', (SELECT id FROM compartments WHERE session_id='origin'))",
            [],
        ).unwrap();
    });
    db.with_connection(|conn| Rows::read(conn, &origin, &fork, 2, &shared(2)))
        .unwrap()
        .write(&db, &fork)
        .unwrap();
    let fork_rows = db.compartments("host", "fork").unwrap();
    assert_eq!(fork_rows.len(), 1);
    db.with_connection(|conn| {
        let facts: i64 = conn
            .query_row("SELECT count(*) FROM memory_pending_facts", [], |row| {
                row.get(0)
            })
            .unwrap();
        let publications: i64 = conn
            .query_row("SELECT count(*) FROM memory_publications", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!((facts, publications), (1, 1));
    });
}

#[test]
fn measure_fork_copy_lock_with_large_shared_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let (origin, fork) = keys();
    db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        for sequence in 1..=2_000 {
            summary(&tx, sequence, sequence * 50);
        }
        tx.commit().unwrap();
    });
    let messages = shared(100_000);
    let plan = db
        .with_connection(|conn| Rows::read(conn, &origin, &fork, 100_000, &messages))
        .unwrap();
    let held = plan.write(&db, &fork).unwrap();
    eprintln!(
        "fork copy: 2000 summaries, 100000 shared messages, longest write transaction {:.3} ms",
        held.as_secs_f64() * 1_000.0
    );
    assert!(held < Duration::from_millis(250), "longest write: {held:?}");
    assert_eq!(db.compartments("host", "fork").unwrap().len(), 2_000);
}
