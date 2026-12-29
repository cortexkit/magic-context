use super::*;
use crate::context_db::{add_session_note_on, NoteScope};
use crate::memory_levels::{NewRow, SUMMARY_ONLY_STAGE_KEY};

#[test]
fn summary_only_publication_refuses_a_fact_and_its_evidence_block() {
    let mut conn = ContextDb::fresh_in_memory();
    let tx = conn.transaction().unwrap();
    tx.execute(
        "INSERT INTO memory_publications(publication_id,project_path,source_session_id)
         VALUES ('pub', ?1, 'chat')",
        [SUMMARY_ONLY_STAGE_KEY],
    )
    .unwrap();
    let mut publication = Publication {
        send: Send {
            publication_id: "pub".into(),
            run_attempt: 1,
            stage_key: "send".into(),
            chunk: (1, 3),
        },
        project: SUMMARY_ONLY_STAGE_KEY.into(),
        session: "chat".into(),
        blocks: vec![PrintedBlock {
            role: "U".into(),
            start: 2,
            end: 2,
            parts: vec!["Evidence".into()],
            text_end: 0,
        }],
        candidates: vec![FactCandidate {
            category: "architecture".into(),
            content: "An anchored fact".into(),
            origin_compartment_index: Some(1),
            source_ranges: vec![FactSourceRange { start: 2, end: 2 }],
        }],
    };
    let result = commit(&tx, &publication, &[], &[(1, 3)], 1);
    assert!(
        matches!(result, Err(rusqlite::Error::ToSqlConversionFailure(error)) if error.is::<Unpublishable>())
    );

    // A caller cannot turn the send into a source of facts by naming a real project.
    publication.project = "pj-later".into();
    assert!(commit(&tx, &publication, &[], &[(1, 3)], 1).is_err());
    let counts = tx
        .query_row(
            "SELECT commit_order, (SELECT count(*) FROM memory_pending_facts),
                (SELECT count(*) FROM memory_fact_blocks) FROM memory_publications",
            [],
            |row| {
                Ok((
                    row.get::<_, Option<i64>>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(counts, (None, 0, 0));
}

#[test]
fn the_store_refuses_a_memory_and_a_note_under_the_summary_only_key() {
    let mut conn = ContextDb::fresh_in_memory();
    let tx = conn.transaction().unwrap();
    let mut memory = NewRow {
        level: "project".into(),
        owner_id: "pj-real".into(),
        category_id: "swe:architecture".into(),
        origin_profile: None,
        source_ordinals_json: None,
        expiry: Default::default(),
    };
    let save = |project, memory: &NewRow| {
        crate::memory_writes::insert_memory(
            &tx,
            memory,
            project,
            "ARCHITECTURE",
            "Something to keep",
            "chat",
            "manual",
            None,
        )
    };
    assert!(save(SUMMARY_ONLY_STAGE_KEY, &memory).is_err());
    memory.owner_id = SUMMARY_ONLY_STAGE_KEY.into();
    assert!(save("pj-real", &memory).is_err());

    let mut scope = NoteScope {
        harness: "pi".into(),
        session: "chat".into(),
        project: Some(SUMMARY_ONLY_STAGE_KEY.into()),
    };
    assert!(add_session_note_on(&tx, &scope, "A note", None, 1).is_err());
    let rows = tx
        .query_row(
            "SELECT (SELECT count(*) FROM memories), (SELECT count(*) FROM notes)",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .unwrap();
    assert_eq!(rows, (0, 0));

    memory.owner_id = "pj-real".into();
    save("pj-real", &memory).unwrap();
    scope.project = None;
    add_session_note_on(&tx, &scope, "A chat note with no project is fine", None, 1).unwrap();
}
