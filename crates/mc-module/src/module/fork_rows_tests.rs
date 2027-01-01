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

fn copy_through_two(db: &ContextDb) {
    let (origin, fork) = keys();
    db.with_connection(|conn| Rows::read(conn, &origin, &fork, 2, &shared(2), true))
        .unwrap()
        .write(db, &fork)
        .unwrap();
}

#[test]
fn fork_files_summary_words_under_its_own_name_and_can_read_an_older_fork() {
    use crate::move_in::tests::{summary_word_hits, summary_word_integrity};

    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        summary(conn, 1, 2);
        conn.execute_batch("UPDATE compartments SET words_key='hDEADxBEEF0'")
            .unwrap();
    });
    copy_through_two(&db);
    db.with_connection(|conn| {
        assert!(conn.query_row("SELECT words_key IS NULL FROM compartments WHERE session_id='fork'",
            [], |r| r.get::<_, bool>(0)).unwrap());
        assert_eq!(summary_word_hits(conn, "host", "fork", "summary"), 1);

        // The older fork copied every non-id column except for the new name.
        let columns = conn.prepare("SELECT name FROM pragma_table_info('compartments') WHERE name<>'id' ORDER BY cid")
            .unwrap().query_map([], |r| r.get::<_, String>(0)).unwrap()
            .collect::<Result<Vec<_>, _>>().unwrap();
        let copied = columns.iter().map(|name| if name == "session_id" { "'old-fork'" } else { name }).collect::<Vec<_>>().join(",");
        conn.execute_batch(&format!("INSERT INTO compartments({}) SELECT {copied} FROM compartments WHERE session_id='origin'", columns.join(","))).unwrap();
        assert_eq!(summary_word_hits(conn, "host", "old-fork", "summary"), 1);
        conn.execute_batch("DELETE FROM compartments WHERE session_id='old-fork'").unwrap();
        assert_eq!(summary_word_hits(conn, "host", "old-fork", "summary"), 0);
        assert_eq!(summary_word_hits(conn, "host", "origin", "summary"), 1);
        summary_word_integrity(conn);
    });
}

#[test]
fn fork_copies_only_notes_anchored_in_the_shared_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        conn.execute_batch(
            "INSERT INTO notes(session_id,harness,type,content,anchor_ordinal,created_at,updated_at) VALUES
             ('origin','host','session','shared note',2,1,1),
             ('origin','host','session','unshared note',3,1,1);",
        ).unwrap();
    });
    copy_through_two(&db);
    let copied = db.with_connection(|conn| {
        let mut stmt = conn.prepare("SELECT content FROM notes WHERE session_id='fork' AND harness='host' ORDER BY anchor_ordinal").unwrap();
        stmt.query_map([], |row| row.get::<_, String>(0)).unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap()
    });
    assert_eq!(copied, ["shared note"]);
}

#[test]
fn fork_copies_only_stretches_that_end_in_the_shared_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        summary(conn, 1, 2);
        // Even when every referenced compartment fits, the stretch's own
        // recorded range must fit before its text can be copied.
        conn.execute_batch(
            "INSERT INTO history_stretches(session_id,harness,stretch_index,first_sequence,last_sequence,
                first_message,last_message,members,input_tokens,input_fingerprint,created_at,p1,written_at) VALUES
             ('origin','host',1,1,1,1,2,1,100,'one',1,'shared stretch',1),
             ('origin','host',2,1,1,1,3,1,100,'two',1,'crossing stretch',1);",
        ).unwrap();
    });
    copy_through_two(&db);
    let copied = db.with_connection(|conn| {
        let mut stmt = conn.prepare("SELECT p1 FROM history_stretches WHERE session_id='fork' AND harness='host' ORDER BY stretch_index").unwrap();
        stmt.query_map([], |row| row.get::<_, String>(0)).unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap()
    });
    assert_eq!(copied, ["shared stretch"]);
}

#[test]
fn fork_copies_embeddings_only_for_copied_summaries() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let (origin, fork) = keys();
    db.with_connection(|conn| {
        summary(conn, 1, 2);
        summary(conn, 2, 4);
        conn.execute_batch(
            "INSERT INTO compartment_chunk_embeddings(compartment_id,session_id,harness,project_path,
                start_ordinal,end_ordinal,chunk_hash,model_id,dims,vector,created_at)
             SELECT id, session_id, harness, '/project', start_message, end_message,
                'chunk-' || sequence, 'model', 1, zeroblob(4), 1 FROM compartments;",
        ).unwrap();
    });
    let plan = db
        .with_connection(|conn| Rows::read(conn, &origin, &fork, 2, &shared(2), true))
        .unwrap();
    let embeddings = plan
        .0
        .iter()
        .find(|table| table.name == "compartment_chunk_embeddings")
        .unwrap();
    assert_eq!(
        embeddings.values.len(),
        1,
        "only the shared summary's embedding should be selected"
    );
    plan.write(&db, &fork).unwrap();
    let copied = db.with_connection(|conn| conn.query_row(
        "SELECT e.chunk_hash, c.session_id, c.sequence FROM compartment_chunk_embeddings e
         JOIN compartments c ON c.id=e.compartment_id WHERE e.session_id='fork' AND e.harness='host'",
        [], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, i64>(2)?)),
    ).unwrap());
    assert_eq!(copied, ("chunk-1".into(), "fork".into(), 1));
}

#[test]
fn fork_does_not_inherit_the_origins_stretch_attempts() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        summary(conn, 1, 2);
        conn.execute_batch(
            "INSERT INTO history_stretches(session_id,harness,stretch_index,first_sequence,last_sequence,
                first_message,last_message,members,input_tokens,input_fingerprint,created_at,p1,written_at,attempts) VALUES
             ('origin','host',1,1,1,1,2,1,100,'input',1,'completed after retries',1,3);",
        ).unwrap();
    });
    copy_through_two(&db);
    let attempts = |session| {
        db.with_connection(|conn| {
            conn.query_row(
                "SELECT attempts FROM history_stretches WHERE session_id=?1 AND harness='host'",
                [session],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        })
    };
    assert_eq!(attempts("fork"), 0);
    assert_eq!(attempts("origin"), 3);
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
        db.with_connection(|conn| Rows::read(conn, &origin, &fork, 2, &shared(2), true))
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
    db.with_connection(|conn| Rows::read(conn, &origin, &fork, 3, &shared(3), true))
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
    db.with_connection(|conn| Rows::read(conn, &origin, &fork, 2, &shared(2), true))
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
        .with_connection(|conn| Rows::read(conn, &origin, &fork, 100_000, &messages, true))
        .unwrap();
    let held = plan.write(&db, &fork).unwrap();
    eprintln!(
        "fork copy: 2000 summaries, 100000 shared messages, longest write transaction {:.3} ms",
        held.as_secs_f64() * 1_000.0
    );
    assert!(held < Duration::from_millis(250), "longest write: {held:?}");
    assert_eq!(db.compartments("host", "fork").unwrap().len(), 2_000);
}
